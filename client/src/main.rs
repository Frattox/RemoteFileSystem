use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, 
    ReplyData, ReplyDirectory, ReplyEntry, Request, ReplyOpen,
    TimeOrNow, ReplyWrite, ReplyEmpty, ReplyCreate,
};
use std::time::{SystemTime, UNIX_EPOCH, Duration};
use serde::{Deserialize, Serialize};
use reqwest::blocking::Client;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex};
use lru::LruCache; 
use std::num::NonZeroUsize;
use std::thread;
use std::fs;
use ctrlc;
use std::process::Command;
use libc::{EIO, ENOENT, EEXIST, ENOTEMPTY}; 
use lazy_static::lazy_static;
use std::fs::File;
use daemonize::Daemonize;

// struct per ricevere i metadati dal server (GET /attr)
#[derive(Debug, Deserialize)]
struct FileMeta {
    kind: String, 
    size: u64,
    mtime_secs: u64,
    permissions: u32,
    uid: u32,
    gid: u32,
}

// struct per inviare le modifiche dei metadati al server (POST /setattr)
#[derive(Debug, Serialize)]
struct SetAttrPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mtime_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    atime_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>, 
}

lazy_static! {
    static ref FILE_SIZES: Mutex<HashMap<String, u64>> = Mutex::new(HashMap::new());
}

#[derive(Debug)]
struct RemoteFS {
    client: Client,
    base_url: String,
    ino_to_path: HashMap<u64, PathBuf>, 
    path_to_ino: HashMap<PathBuf, u64>, 
    next_ino: u64,
    open_flags: Mutex<HashMap<u64, i32>>, 
    attr_cache: Mutex<LruCache<u64, (FileAttr, SystemTime)>>, 
}

impl RemoteFS {
    fn new(base_url: &str) -> Self {
        let cache_size = NonZeroUsize::new(1000).unwrap();
        let mut fs = Self {
            client: Client::new(),
            base_url: base_url.to_string(),
            ino_to_path: HashMap::new(),
            path_to_ino: HashMap::new(),
            next_ino: 2, 
            open_flags: Mutex::new(HashMap::new()),
            attr_cache: Mutex::new(LruCache::new(cache_size.into())),
        };
        fs.ino_to_path.insert(1, PathBuf::from("")); 
        fs.path_to_ino.insert(PathBuf::from(""), 1);
        fs
    }

    fn get_ino_for_path(&mut self, path: &Path) -> u64 {
        if let Some(&ino) = self.path_to_ino.get(path) {
            ino
        } else {
            let ino = self.next_ino;
            self.next_ino += 1;
            self.path_to_ino.insert(path.to_path_buf(), ino);
            self.ino_to_path.insert(ino, path.to_path_buf());
            ino
        }
    }

    fn get_path_by_ino(&self, ino: u64) -> Option<&Path> {
        self.ino_to_path.get(&ino).map(|p| p.as_path())
    }
    
    fn remove_entry_by_path(&mut self, path: &Path) {
        if let Some(ino) = self.path_to_ino.remove(path) {
            self.ino_to_path.remove(&ino);
        }
    }
    
    fn invalidate_cache(&mut self, ino: u64) {
        self.attr_cache.lock().unwrap().pop(&ino);
    }
    
    // recupera i metadati dal server
    fn fetch_attr(&self, path: &Path, ino: u64) -> Result<FileAttr, Box<dyn std::error::Error>> {
        // se ino == 1, è la root e quindi ritorna attributi fissi senza fare richiesta al server
        if ino == 1 {
            return Ok(FileAttr {
                ino, size: 0, blocks: 0, kind: FileType::Directory, perm: 0o755, nlink: 2,
                uid: 1000, gid: 1000, rdev: 0, flags: 0, blksize: 512,
                atime: SystemTime::now(), mtime: SystemTime::now(), ctime: SystemTime::now(), crtime: SystemTime::now(),
            });
        }

        let path_str = path.to_string_lossy(); //converte il Path in stringa
        let url = format!("{}/attr/{}", self.base_url, path_str);

        let resp = self.client.get(&url).timeout(Duration::from_secs(3)).send()?;

        if !resp.status().is_success() {
            return Err(From::from("File not found"));
        }

        let meta: FileMeta = resp.json()?;

        let kind = if meta.kind == "dir" { FileType::Directory } else { FileType::RegularFile };
        // converte i secondi Unix dal server in SystemTime locale
        let mtime = UNIX_EPOCH + Duration::from_secs(meta.mtime_secs); 
        let perm = meta.permissions as u16;

        Ok(FileAttr {
            ino,
            size: meta.size,
            blocks: (meta.size + 511) / 512,
            kind,
            perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: meta.uid,
            gid: meta.gid,
            rdev: 0,
            flags: 0,
            blksize: 512,
            atime: SystemTime::now(), 
            mtime, // Qui usiamo il tempo reale ricevuto dal server
            ctime: SystemTime::now(),
            crtime: SystemTime::now(),
        })
    }

    fn get_attr_cached(&mut self, path: &Path, ino: u64) -> Result<FileAttr, Box<dyn std::error::Error>> {
        let ttl_duration = Duration::new(10, 0); 
        let now = SystemTime::now();

        {
            let mut cache = self.attr_cache.lock().unwrap();
            if let Some((attr, expiration)) = cache.get(&ino) {
                if *expiration > now {
                    return Ok(*attr);
                }
            }
        }

        let attr = self.fetch_attr(path, ino)?;
        let expiration = now + ttl_duration;
        self.attr_cache.lock().unwrap().put(ino, (attr, expiration));
        Ok(attr)
    }

    fn update_file_size(&self, path: &Path, offset: u64, bytes_written: u64) {
        let path_str = path.to_string_lossy().to_string();
        let mut cache = FILE_SIZES.lock().unwrap();
        let current = cache.get(&path_str).cloned().unwrap_or(0); // 0 se non esiste ancora
        // posso scrivere oltre la fine del file o anche in mezzo, dipende dall'offset
        let new_size = std::cmp::max(current, offset + bytes_written);
        cache.insert(path_str, new_size);
    }
}

impl Filesystem for RemoteFS {
    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let ttl = Duration::new(10, 0); 
        let path = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };

        match self.get_attr_cached(&path, ino) {
            Ok(attr) => reply.attr(&ttl, &attr),  //invio a FUSE gli attributi (FileAttr)
            Err(_) => reply.error(ENOENT),
        }
    }

    // chiamato quando il kernel vuole scoprire se un file esiste in una directory.
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let ttl: Duration = Duration::new(10, 0);
        let parent_path = match self.get_path_by_ino(parent) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };
        let child_name = name.to_string_lossy();
        let child_path = parent_path.join(&*child_name);
        let ino = self.get_ino_for_path(&child_path); 

        match self.get_attr_cached(&child_path, ino) {
            Ok(attr) => reply.entry(&ttl, &attr, 0),
            Err(_) => reply.error(ENOENT), 
        }
    }

    fn readdir(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
        let path = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };
        let parent_ino = if ino == 1 { 1 } else { path.parent().and_then(|p| self.path_to_ino.get(p)).copied().unwrap_or(1) };

        let mut entries: Vec<(u64, String, FileType)> = vec![
            (ino, ".".to_string(), FileType::Directory),
            (parent_ino, "..".to_string(), FileType::Directory),
        ];

        if let Ok(resp) = self.client.get(format!("{}/list/{}", self.base_url, path.to_string_lossy())).timeout(Duration::from_secs(1)).send() {
            if resp.status().is_success() {
                if let Ok(files) = resp.json::<Vec<String>>() {
                    for name in files {
                        let child_path = path.join(&name);
                        let ino_child = self.get_ino_for_path(&child_path);
                        entries.push((ino_child, name, FileType::RegularFile));
                    }
                }
            }
        }

        for (i, (e_ino, name, kind)) in entries.into_iter().enumerate().skip(offset as usize) {
            // fuse ha un limite sul numero di entry che può inviare in una singola risposta
            if reply.add(e_ino, (i + 1) as i64, kind, name) { break; } // per evitare overflow del buffer quando torna true è pieno
        }
        reply.ok();
    }
    
    fn read(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, size: u32, _flags: i32, _lock_owner: Option<u64>, reply: ReplyData) {
        let path = match self.get_path_by_ino(ino) {
            Some(p) => p.to_string_lossy().to_string(),
            None => { reply.error(ENOENT); return; }
        };
        let start = offset as u64;
        let end = start + size as u64 - 1;
        let url = format!("{}/files/{}", self.base_url, path);

        match self.client.get(&url).header("Range", format!("bytes={}-{}", start, end)).send().and_then(|r| r.bytes()) {
            Ok(chunk) => reply.data(&chunk),
            Err(_) => reply.error(EIO),
        }
    }
    
    fn setattr(&mut self, _req: &Request<'_>, ino: u64, _mode: Option<u32>, _uid: Option<u32>, _gid: Option<u32>, _size: Option<u64>, _atime: Option<TimeOrNow>, _mtime: Option<TimeOrNow>, _ctime: Option<SystemTime>, _fh: Option<u64>, _crtime: Option<SystemTime>, _chgtime: Option<SystemTime>, _bkuptime: Option<SystemTime>, _flags: Option<u32>, reply: ReplyAttr) {
        let path_owned = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) { 
            Some(p) => p, 
            None => { reply.error(ENOENT); return; } 
        };
        let path = path_owned.as_path();

        let mut payload = SetAttrPayload { mode: None, mtime_secs: None, atime_secs: None, size: None };
        let mut needs_update = false;

        let get_time_secs = |time_val: TimeOrNow| -> Option<u64> {
            match time_val {
                TimeOrNow::SpecificTime(t) => t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs()),
                TimeOrNow::Now => SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs()),
            }
        };

        // gestione dimensione file (truncate)
        if let Some(new_size) = _size {
            let url = format!("{}/files/{}?offset={}", self.base_url, path.to_string_lossy(), new_size);
            let _ = self.client.put(&url).body(Vec::new()).send();
            self.update_file_size(path, 0, new_size);
        }

        // gestione permessi (chmod)
        if let Some(mode) = _mode {
            payload.mode = Some(mode);
            needs_update = true;
        }

        // gestione mtime (ultima modifica, touch file)
        if let Some(time_val) = _mtime {
            if let Some(secs) = get_time_secs(time_val) {
                payload.mtime_secs = Some(secs);
                needs_update = true;
            }
        }

        // gestione atime (ultimo accesso)
        if let Some(time_val) = _atime {
            if let Some(secs) = get_time_secs(time_val) {
                payload.atime_secs = Some(secs);
                needs_update = true;
            }
        }

        // invia la richiesta POST se ci sono aggiornamenti
        if needs_update {
            let url = format!("{}/setattr/{}", self.base_url, path.to_string_lossy());
            let _ = self.client.post(&url).json(&payload).send();
        }

        // invalida la cache e risponde con gli attributi freschi
        self.invalidate_cache(ino);
        let ttl = Duration::new(0, 0); // attributi freschi, non tenere in cache
        
        match self.fetch_attr(path, ino) {
            Ok(attr) => reply.attr(&ttl, &attr),
            Err(_) => reply.error(ENOENT),
        }
    }

    fn write(&mut self, _req: &Request<'_>, ino: u64, _fh: u64, mut offset: i64, data: &[u8], _flags: u32, _lock_owner: i32, _context: Option<u64>, reply: ReplyWrite) {
        let path = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) { 
            Some(p) => p, 
            None => { reply.error(ENOENT); return; } 
        };
        const O_APPEND: i32 = 0x400; //costante standard Unix per modalità Append
        let append_flag = { self.open_flags.lock().unwrap().get(&ino).cloned() };

        if let Some(flags) = append_flag { // controlla se il file è stato aperto in modalità append
            if flags & O_APPEND != 0 {
                // recupera la dimensione attuale del file per calcolare l'offset di scrittura
                offset = self.get_attr_cached(&path, ino).map(|a| a.size as i64).unwrap_or(offset);
            }
        }

        let url = format!("{}/files/{}?offset={}", self.base_url, path.to_string_lossy(), offset);

        match self.client.put(&url).body(data.to_vec()).send() {
            Ok(resp) if resp.status().is_success() => {
                self.invalidate_cache(ino);
                self.update_file_size(&path, offset as u64, data.len() as u64);
                reply.written(data.len() as u32);
            }
            _ => reply.error(EIO),
        }
    }

    fn create(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, _flags: i32, reply: ReplyCreate) {
        let parent_path = match self.get_path_by_ino(parent) { 
            Some(p) => p, 
            None => { reply.error(ENOENT); return; } 
        };
        let child_name = name.to_string_lossy();
        let full_path = parent_path.join(&*child_name);
        let url = format!("{}/files/{}", self.base_url, full_path.to_string_lossy());
        let ino = self.get_ino_for_path(&full_path);

        match self.client.put(&url).body("").send() {
            Ok(resp) => {
                let ttl = Duration::new(1, 0); 
                if resp.status().as_u16() == 409 { reply.error(EEXIST); return; }
                self.invalidate_cache(parent);
                let full_path_owned = full_path.to_path_buf();
                match self.get_attr_cached(&full_path_owned, ino) {
                    Ok(attr) => reply.created(&ttl, &attr, 0, 0, 0),
                    Err(_) => reply.error(EIO),
                }
            }
            Err(_) => reply.error(EIO),
        }
    }
    
    fn rename(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, newparent: u64, newname: &OsStr, _flags: u32, reply: ReplyEmpty) {
        let old_parent_path = match self.get_path_by_ino(parent) { 
            Some(p) => p, 
            None => { reply.error(ENOENT); return; } 
        };
        let new_parent_path = match self.get_path_by_ino(newparent) { 
            Some(p) => p, 
            None => { reply.error(ENOENT); return; } 
        };
        let old_path = old_parent_path.join(name);
        let new_path = new_parent_path.join(newname);
        let old_path_str = old_path.to_string_lossy();
        let new_path_str = new_path.to_string_lossy();
        let url = format!("{}/rename/{}/{}", self.base_url, old_path_str, new_path_str);

        match self.client.post(&url).send() {
            Ok(resp) if resp.status().is_success() => {
                if let Some(ino) = self.path_to_ino.remove(&old_path) {
                    self.path_to_ino.insert(new_path.clone(), ino);
                    self.ino_to_path.insert(ino, new_path); 
                    self.invalidate_cache(parent);
                    self.invalidate_cache(newparent);
                }
                reply.ok();
            }
            Ok(resp) if resp.status().as_u16() == 409 => reply.error(EEXIST),
            _ => reply.error(EIO),
        }
    }

    //rm
    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let parent_path = match self.get_path_by_ino(parent) { 
            Some(p) => p, 
            None => { reply.error(ENOENT); return; } 
        };
        let full_path = parent_path.join(name);
        let url = format!("{}/files/{}", self.base_url, full_path.to_string_lossy());

        match self.client.delete(&url).send() {
            Ok(resp) if resp.status().is_success() => {
                self.invalidate_cache(parent);
                self.remove_entry_by_path(&full_path);
                reply.ok();
            }
            _ => reply.error(EIO),
        }
    }
    
    fn mkdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, reply: ReplyEntry) {
        let parent_path = match self.get_path_by_ino(parent) { 
            Some(p) => p, 
            None => { reply.error(ENOENT); return; } 
        };
        let full_path = parent_path.join(name);
        let url = format!("{}/mkdir/{}", self.base_url, full_path.to_string_lossy());
        let ino = self.get_ino_for_path(&full_path);

        match self.client.post(&url).send() {
            Ok(resp) if resp.status().is_success() => {
                let ttl = Duration::new(3, 0);
                self.invalidate_cache(parent); 
                let full_path_owned = full_path.to_path_buf();
                match self.get_attr_cached(&full_path_owned, ino) {
                    Ok(mut attr) => { attr.kind = FileType::Directory; reply.entry(&ttl, &attr, 0) },
                    Err(_) => reply.error(EIO),
                }
            }
            Ok(resp) if resp.status().as_u16() == 409 => reply.error(EEXIST),
            _ => reply.error(EIO),
        }
    }
    
    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let parent_path = match self.get_path_by_ino(parent) { 
            Some(p) => p, 
            None => { reply.error(ENOENT); return; } 
        };
        let full_path = parent_path.join(name);
        let url = format!("{}/files/{}", self.base_url, full_path.to_string_lossy()); 

        match self.client.delete(&url).send() {
            Ok(resp) => {
                if resp.status().is_success() {
                    self.invalidate_cache(parent);
                    self.remove_entry_by_path(&full_path);
                    reply.ok();
                } else if resp.status().as_u16() == 409 { 
                    reply.error(ENOTEMPTY); 
                } else { 
                    reply.error(EIO); 
                }
            }
            _ => reply.error(EIO), 
        }
    }
    
    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        self.open_flags.lock().unwrap().insert(ino, flags);
        reply.opened(1, 0);
    }

    fn destroy(&mut self) {
        println!("Filesystem smontato correttamente");
    }
}

fn main() {
    let home_dir = std::env::var("HOME").expect("HOME environment variable not set");
    let mountpoint = format!("{}/remote-fs", home_dir);
    
    // file di log (devono essere creati PRIMA della daemonizzazione)
    let stdout_log = File::create(format!("/tmp/remotefs.out")).unwrap();
    let stderr_log = File::create(format!("/tmp/remotefs.err")).unwrap();
    
    if !std::path::Path::new(&mountpoint).exists() { fs::create_dir_all(&mountpoint).expect("Errore creando mountpoint"); }
    
    let daemonize = Daemonize::new()
        .pid_file("/tmp/remotefs.pid") 
        .chown_pid_file(true)
        .working_directory("/tmp") 
        .stdout(stdout_log) 
        .stderr(stderr_log); 

    // avvio della Daemonizzazione
    match daemonize.start() {
        Ok(_) => {
            // scrive solo nel file /tmp/remotefs.out
            println!("Successo! Il client ora gira in background.");
            println!("Provo a montare il filesystem su {}", mountpoint);
            
            let mountpoint_ctrlc = mountpoint.clone();

            // imposta l'handler per lo spegnimento pulito
            ctrlc::set_handler(move || {
                println!("\nRicevuto segnale di stop! Smonto il filesystem (lazy)...");
                thread::sleep(Duration::from_millis(50));
                let _ = Command::new("fusermount").arg("-uz").arg(&mountpoint_ctrlc).status();
            }).expect("Errore impostando handler Ctrl+C");

            // montaggio del Filesystem
            let options = vec![MountOption::FSName("remotefs".to_string()), MountOption::AutoUnmount, MountOption::DefaultPermissions];
            //let fs = RemoteFS::new("http://10.160.156.251:8080");
            let fs = RemoteFS::new("http://localhost:8080");
            
            // questo blocca il demone finché non viene smontato
            fuser::mount2(fs, &mountpoint, &options).unwrap();
            
            // log finale dopo lo smontaggio
            println!("Filesystem smontato correttamente");

            // --- FINE ESECUZIONE DEL PROCESSO DEMONE ---
        },
        Err(e) => {
            eprintln!("Errore critico durante la daemonizzazione: {}", e);
            return;
        },
    }
}