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
                ino, size: 0, blocks: 0, kind: FileType::Directory, perm: 0o755, nlink: 2,
                atime: SystemTime::now(), mtime: SystemTime::now(), ctime: SystemTime::now(), crtime: SystemTime::now(), 
                uid: 1000, gid: 1000, rdev: 0, flags: 0, blksize: 512,
            });
        }
        
        let url = format!("{}/files/{}", self.base_url, path.to_string_lossy());
        
        let resp = self.client.head(&url).send()?;
        
        if resp.status().is_success() {
            let size = resp.headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            
            let kind = if path.extension().is_none() && path.file_name().is_some() {
                 FileType::Directory
            } else { 
                FileType::RegularFile 
            };
            
            Ok(FileAttr {
                ino, size, blocks: (size + 511) / 512, 
                kind: kind, perm: if kind == FileType::Directory { 0o755 } else { 0o644 }, 
                nlink: 1, uid: 1000, gid: 1000, rdev: 0, flags: 0, blksize: 512,
                atime: SystemTime::now(), mtime: SystemTime::now(), ctime: SystemTime::now(), crtime: SystemTime::now(), 
            })
        } else {
            Err(resp.error_for_status().unwrap_err())
        }
    }

    fn get_attr_cached(&mut self, path: &Path, ino: u64) -> Result<FileAttr, reqwest::Error> {
        let ttl_duration = Duration::from_secs(3); 
        let now = SystemTime::now();

        // 1. Controlla la cache
        {
            let mut cache = self.attr_cache.lock().unwrap();
            if let Some((attr, expiration)) = cache.get(&ino) {
                if *expiration > now {
                    return Ok(*attr); 
                }
            }
        }
        
        // 2. Cache miss o scaduta: Richiedi al server
        let attr = self.fetch_attr(path, ino)?;
        
        // 3. Salva nella cache
        let expiration = now + ttl_duration;
        self.attr_cache.lock().unwrap().put(ino, (attr, expiration));

        Ok(attr)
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

    fn readdir(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
        let path_to_list = match self.get_path_by_ino(ino) {
            Some(p) => p.to_string_lossy().to_string(),
            None => { reply.error(ENOENT); return; }
        };
        
        let parent_ino = if ino == 1 {
            1
        } else {
            self.get_path_by_ino(ino)
                .unwrap_or(&PathBuf::from(""))
                .parent()
                .and_then(|p| self.path_to_ino.get(p))
                .copied()
                .unwrap_or(1)
        };


        let mut entries_to_add: Vec<(u64, String)> = vec![
            (ino, ".".to_string()),
            (parent_ino, "..".to_string()),
        ];
        
        if let Ok(resp) = self.client.get(format!("{}/list/{}", self.base_url, path_to_list)).send() {
            if let Ok(files) = resp.json::<Vec<String>>() {
                for name in files {
                    let full_child_path = self.get_path_by_ino(ino).unwrap().join(&name);
                    let file_ino = self.get_ino_for_path(&full_child_path);
                    
                    entries_to_add.push((file_ino, name)); 
                }
            }
        }
    
        for (i, (current_ino, name)) in entries_to_add.into_iter().enumerate().skip(offset as usize) {
             let offset_i64: i64 = i as i64 + 1;
             
             let kind = if name == "." || name == ".." {
                 FileType::Directory
             } else { 
                 // Ottieni il percorso per determinare se è un file o una directory
                 let full_path = self.get_path_by_ino(current_ino).unwrap();
                 if full_path.extension().is_some() {
                     FileType::RegularFile
                 } else {
                     FileType::Directory
                 }
             };
            
            if reply.add(current_ino, offset_i64, kind, name) {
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
        let name = match self.get_path_by_ino(ino) {
            Some(n) => n.to_string_lossy().to_string(),
            None => { reply.error(ENOENT); return; }
        };

        if let Ok(resp) = self.client.get(format!("{}/files/{}", self.base_url, name))
            .send()
            .and_then(|r| r.bytes())
        {
            let content = resp.as_ref();
            let start = offset as usize;
            if start >= content.len() {
                reply.data(&[]);
                return;
            }
            let end = std::cmp::min(start + size as usize, content.len());
            reply.data(&content[start..end]);
        } else {
            reply.error(libc::EIO);
        }
    }
    
    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        _size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        // 1. Otteniamo e cloniamo il percorso per terminare il prestito immutabile immediatamente.
        let path_owned = match self.get_path_by_ino(ino).map(|p| p.to_path_buf()) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };
        let path = path_owned.as_path(); // Usiamo un riferimento &Path quando serve

        // 2. Truncate (modifica della dimensione: richiesto dal sistema per preparare la scrittura o per troncare)
        if let Some(new_size) = _size {
            // La logica lato server usa PUT con offset=X per truncare.
            let url = format!("{}/files/{}?offset={}", self.base_url, path.to_string_lossy(), new_size);
            let _ = self.client.put(&url)
                .body(Vec::new()) // Invia un body vuoto
                .send();
        }

        // 3. Invalida la cache del file dopo l'operazione di scrittura/truncate.
        //    Qui self è mutabile senza conflitti.
        self.invalidate_cache(ino);

        // 4. Risposta finale: usa la cache per restituire i nuovi attributi.
        let ttl = Duration::new(3, 0); 
        match self.get_attr_cached(path, ino) {
            Ok(attr) => reply.attr(&ttl, &attr),
            Err(_) => reply.error(ENOENT),
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        mut offset: i64,
        data: &[u8],
        _flags: u32,
        _lock_owner: i32,
        _context: Option<u64>,
        reply: ReplyWrite,
    ) {
        let path_str = match self.get_path_by_ino(ino).map(|p| p.to_string_lossy().to_string()) {
            Some(n) => n,
            None => { reply.error(ENOENT); return; }
        };

        const O_APPEND: i32 = 0x400; 
        
        // Correzione E0502: Gestione del prestito per open_flags
        let flags_option = self.open_flags.lock().unwrap().get(&ino).copied();
        
        if let Some(flags) = flags_option {
            if flags & O_APPEND != 0 {
                // Necessario usare get_attr_cached qui per l'offset
                match self.get_attr_cached(Path::new(&path_str), ino) {
                    Ok(attr) => offset = attr.size as i64,
                    Err(_) => { reply.error(EIO); return; }
                }
            }
        }
        
        let url = format!("{}/files/{}?offset={}", self.base_url, path_str, offset);

        if self.client.put(&url).body(data.to_vec()).send().is_ok() {
            self.invalidate_cache(ino);
            reply.written(data.len() as u32);
        } else {
            reply.error(libc::EIO);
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