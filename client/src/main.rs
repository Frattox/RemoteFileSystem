use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, 
    ReplyData, ReplyDirectory, ReplyEntry, Request, ReplyOpen,
    TimeOrNow, ReplyWrite, ReplyEmpty, ReplyCreate,
};
use reqwest::blocking::Client;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::sync::{Mutex};
// Importazioni aggiuntive per Caching e utility
use lru::LruCache; 
use std::num::NonZeroUsize;
use std::thread;

use std::fs;
use ctrlc;
use std::process::Command;
use libc::{EIO, ENOENT, EEXIST, ENOTEMPTY}; 
use serde::Deserialize;
use lazy_static::lazy_static;

// --- Cache dimensioni file ---
lazy_static! {
    static ref FILE_SIZES: Mutex<HashMap<String, u64>> = Mutex::new(HashMap::new());
}

// Strutture per la comunicazione (semplificate)
#[derive(Debug, Deserialize)]
struct FileList(Vec<String>); 

// Struttura del Filesystem
#[derive(Debug)]
struct RemoteFS {
    client: Client,
    base_url: String,
    
    // Mappe per la gerarchia
    ino_to_path: HashMap<u64, PathBuf>, 
    path_to_ino: HashMap<PathBuf, u64>, 
    
    next_ino: u64,
    open_flags: Mutex<HashMap<u64, i32>>, 
    
    // CACHING LRU con TTL
    attr_cache: Mutex<LruCache<u64, (FileAttr, SystemTime)>>, 
}

impl RemoteFS {
    fn new(base_url: &str) -> Self {
        // Correzione E0308: Conversione corretta
        let cache_size = NonZeroUsize::new(1000).unwrap();
        let mut fs = Self {
            client: Client::new(),
            base_url: base_url.to_string(),
            ino_to_path: HashMap::new(),
            path_to_ino: HashMap::new(),
            next_ino: 2, 
            open_flags: Mutex::new(HashMap::new()),
            // Correzione E0308: Usiamo .into() per convertire NonZeroUsize in usize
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
    
    fn fetch_attr(&self, path: &Path, ino: u64) -> Result<FileAttr, reqwest::Error> {
        if ino == 1 {
            return Ok(FileAttr {
                ino,
                size: 0,
                blocks: 0,
                kind: FileType::Directory,
                perm: 0o755,
                nlink: 2,
                atime: SystemTime::now(),
                mtime: SystemTime::now(),
                ctime: SystemTime::now(),
                crtime: SystemTime::now(),
                uid: 1000,
                gid: 1000,
                rdev: 0,
                flags: 0,
                blksize: 512,
            });
        }

        let path_str = path.to_string_lossy().to_string();

        // prova rapida nella cache locale
        let size = {
            let cache_guard = FILE_SIZES.lock().unwrap();
            cache_guard.get(&path_str).cloned()
        }.unwrap_or_else(|| {
            // Se non in cache: fai HEAD con timeout breve; fallback rapido se fallisce.
            let url = format!("{}/files/{}", self.base_url, path_str);
            let mut size: u64 = 0;

            // HEAD con timeout 1s (rapido)
            if let Ok(resp) = self.client.head(&url).timeout(Duration::from_secs(1)).send() {
                size = resp.headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
            }

            // fallback: GET 0-0 con timeout breve
            if size == 0 {
                if let Ok(get_resp) = self.client
                    .get(&url)
                    .header("Range", "bytes=0-0")
                    .timeout(Duration::from_secs(1))
                    .send()
                {
                    if get_resp.status().is_success() {
                        size = get_resp.headers()
                            .get("content-range")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.split('/').nth(1))
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(1); // fallback sicuro 1 byte
                    }
                }
            }

            // aggiorna cache locale (non blocca più di tanto)
            let mut w = FILE_SIZES.lock().unwrap();
            w.insert(path_str.clone(), size);
            size
        });

        // Evitiamo operazioni HEAD aggiuntive pesanti: assumiamo file se size>0
        let kind = if size > 0 { FileType::RegularFile } else { FileType::RegularFile };

        Ok(FileAttr {
            ino,
            size,
            blocks: if size == 0 { 0 } else { (size + 511) / 512 },
            kind,
            perm: if kind == FileType::Directory { 0o755 } else { 0o644 },
            nlink: 1,
            uid: 1000,
            gid: 1000,
            rdev: 0,
            flags: 0,
            blksize: 512,
            atime: SystemTime::now(),
            mtime: SystemTime::now(),
            ctime: SystemTime::now(),
            crtime: SystemTime::now(),
        })
    }

    fn get_attr_cached(&mut self, path: &Path, ino: u64) -> Result<FileAttr, reqwest::Error> {
        let ttl_duration = Duration::from_secs(3); 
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
        let current = cache.get(&path_str).cloned().unwrap_or(0);
        let new_size = std::cmp::max(current, offset + bytes_written);
        cache.insert(path_str, new_size);
    }
}

impl Filesystem for RemoteFS {
    
    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let ttl = Duration::new(3, 0); 
        
        // Correzione E0502: Creiamo una PathBuf di proprietà per non mantenere il prestito.
        let path = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };

        match self.get_attr_cached(&path, ino) {
            Ok(attr) => reply.attr(&ttl, &attr),
            Err(_) => reply.error(ENOENT),
        }
    }

    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let ttl = Duration::new(3, 0);
        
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

    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        // copia la PathBuf (evita borrow su self)
        let path = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };

        // parent ino
        let parent_ino = if ino == 1 {
            1
        } else {
            path.parent()
                .and_then(|p| self.path_to_ino.get(p))
                .copied()
                .unwrap_or(1)
        };

        // sempre forniamo . e ..
        let mut entries: Vec<(u64, String, FileType)> = vec![
            (ino, ".".to_string(), FileType::Directory),
            (parent_ino, "..".to_string(), FileType::Directory),
        ];

        // prova rapida a ottenere la lista remota con timeout corto
        if let Ok(resp) = self.client
            .get(format!("{}/list/{}", self.base_url, path.to_string_lossy()))
            .timeout(Duration::from_secs(1))
            .send()
        {
            if resp.status().is_success() {
                if let Ok(files) = resp.json::<Vec<String>>() {
                    for name in files {
                        let child_path = path.join(&name);
                        // copia il path per passare a get_ino_for_path
                        let ino_child = self.get_ino_for_path(&child_path);
                        entries.push((ino_child, name, FileType::RegularFile));
                    }
                }
            }
        }

        // riempi la directory rispettando offset
        for (i, (e_ino, name, kind)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(e_ino, (i + 1) as i64, kind, name) {
                break;
            }
        }

        reply.ok();
    }
    
    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let path = match self.get_path_by_ino(ino) {
            Some(p) => p.to_string_lossy().to_string(),
            None => { reply.error(ENOENT); return; }
        };

        let start = offset as u64;
        let end = start + size as u64 - 1;

        let url = format!("{}/files/{}", self.base_url, path);

        match self.client.get(&url)
            .header("Range", format!("bytes={}-{}", start, end))
            .send()
            .and_then(|r| r.bytes())
        {
            Ok(chunk) => reply.data(&chunk),
            Err(_) => reply.error(EIO),
        }
    }
    
    fn setattr(&mut self, _req: &Request<'_>, ino: u64, _mode: Option<u32>, _uid: Option<u32>, _gid: Option<u32>, _size: Option<u64>, _atime: Option<TimeOrNow>, _mtime: Option<TimeOrNow>, _ctime: Option<SystemTime>, _fh: Option<u64>, _crtime: Option<SystemTime>, _chgtime: Option<SystemTime>, _bkuptime: Option<SystemTime>, _flags: Option<u32>, reply: ReplyAttr) {
        let path_owned = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) { Some(p) => p, None => { reply.error(ENOENT); return; } };
        let path = path_owned.as_path();

        if let Some(new_size) = _size {
            let url = format!("{}/files/{}?offset={}", self.base_url, path.to_string_lossy(), new_size);
            let _ = self.client.put(&url).body(Vec::new()).send();
            self.update_file_size(path, 0, new_size);
        }

        self.invalidate_cache(ino);
        let ttl = Duration::new(3, 0); 
        match self.get_attr_cached(path, ino) {
            Ok(attr) => reply.attr(&ttl, &attr),
            Err(_) => reply.error(ENOENT),
        }
    }

    fn write(&mut self, _req: &Request<'_>, ino: u64, _fh: u64, mut offset: i64, data: &[u8], _flags: u32, _lock_owner: i32, _context: Option<u64>, reply: ReplyWrite) {
        let path = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) { Some(p) => p, None => { reply.error(ENOENT); return; } };
        const O_APPEND: i32 = 0x400;

        // Risolto borrow E0502 copiando il valore
        let append_flag = {
            let guard = self.open_flags.lock().unwrap();
            guard.get(&ino).cloned()
        };

        if let Some(flags) = append_flag {
            if flags & O_APPEND != 0 {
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


    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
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
                let ttl = Duration::new(3, 0); 
                if resp.status().as_u16() == 409 { 
                    reply.error(EEXIST);
                    return;
                }
                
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
    
    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        // 1. Costruisci i vecchi e nuovi percorsi completi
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

        // 2. Chiama l'API Rename (richiede implementazione lato server)
        match self.client.post(&url).send() {
            Ok(resp) if resp.status().is_success() => {
                // 3. Aggiorna la cache del client (cruciale!)
                if let Some(ino) = self.path_to_ino.remove(&old_path) {
                    self.path_to_ino.insert(new_path.clone(), ino);
                    self.ino_to_path.insert(ino, new_path); 
                    
                    // Invalida anche la cache del vecchio e nuovo genitore
                    self.invalidate_cache(parent);
                    self.invalidate_cache(newparent);
                }
                reply.ok();
            }
            Ok(resp) if resp.status().as_u16() == 409 => reply.error(EEXIST),
            _ => reply.error(EIO),
        }
    }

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
    
    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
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
                    Ok(mut attr) => {
                        // Forziamo il tipo Directory qui, dato che l'abbiamo appena creata.
                        attr.kind = FileType::Directory; 
                        reply.entry(&ttl, &attr, 0)
                    },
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    
    let home_dir = std::env::var("HOME").expect("HOME environment variable not set");
    let mountpoint = format!("{}/remote-fs", home_dir);

    if !std::path::Path::new(&mountpoint).exists() {
        fs::create_dir_all(&mountpoint).expect("Errore creando mountpoint");
    }

    println!("Provo a montare il filesystem su {}", mountpoint);

    let mountpoint_ctrlc = mountpoint.clone();

    ctrlc::set_handler(move || {
        println!("\nRicevuto Ctrl+C! Smonto il filesystem (lazy)...");
        thread::sleep(Duration::from_millis(50));
        let _ = Command::new("fusermount")
            .arg("-uz") 
            .arg(&mountpoint_ctrlc)
            .status();
    })
    .expect("Errore impostando handler Ctrl+C");

    let options = vec![
        MountOption::FSName("remotefs".to_string()),
        MountOption::AutoUnmount,
        MountOption::DefaultPermissions,
    ];

    let fs = RemoteFS::new("http://localhost:8080");

    fuser::mount2(fs, &mountpoint, &options).unwrap();

    println!("Filesystem smontato correttamente");
}