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
use std::convert::TryInto;
use std::borrow::Cow;

use std::fs;
use ctrlc;
use std::process::Command;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}, Mutex};
use libc::{EIO, ENOENT, EEXIST, ENOTEMPTY}; 
use serde::Deserialize;

// Strutture per la comunicazione (semplificate)
#[derive(Debug, Deserialize)]
struct FileList(Vec<String>); 

// Struttura del Filesystem
struct RemoteFS {
    client: Client,
    base_url: String,
    
    // Mappe per la gerarchia
    ino_to_path: HashMap<u64, PathBuf>, 
    path_to_ino: HashMap<PathBuf, u64>, 
    
    next_ino: u64,
    open_flags: Mutex<HashMap<u64, i32>>, 
}

impl RemoteFS {
    fn new(base_url: &str) -> Self {
        let mut fs = Self {
            client: Client::new(),
            base_url: base_url.to_string(),
            ino_to_path: HashMap::new(),
            path_to_ino: HashMap::new(),
            next_ino: 2, 
            open_flags: Mutex::new(HashMap::new()),
        };
        // Inode 1 è sempre la root, rappresentata da PathBuf::from("")
        fs.ino_to_path.insert(1, PathBuf::from("")); 
        fs.path_to_ino.insert(PathBuf::from(""), 1);
        fs
    }

    // Metodo per trovare/creare inode in base al percorso completo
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
    
    // Helper che usa HEAD per ottenere attributi corretti (Performance!)
    fn fetch_attr(&self, path: &Path, ino: u64) -> Result<FileAttr, reqwest::Error> {
        if ino == 1 {
            return Ok(FileAttr {
                ino, size: 0, blocks: 0, kind: FileType::Directory, perm: 0o755, nlink: 2,
                atime: SystemTime::now(), mtime: SystemTime::now(), ctime: SystemTime::now(), crtime: SystemTime::now(), 
                uid: 1000, gid: 1000, rdev: 0, flags: 0, blksize: 512,
            });
        }
        
        let url = format!("{}/files/{}", self.base_url, path.to_string_lossy());
        
        // USIAMO HEAD per la performance!
        let resp = self.client.head(&url).send()?;
        
        if resp.status().is_success() {
            let size = resp.headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            
            // Tentativo di capire se è Directory o File in base all'esistenza
            let kind = if path.extension().is_none() && path.file_name().is_some() {
                 FileType::Directory // Potrebbe essere una directory se non ha estensione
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
}

impl Filesystem for RemoteFS {
    
    // 1. getattr: Usa HEAD per ottenere attributi veloci
    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let ttl = Duration::new(1, 0);
        if let Some(path) = self.get_path_by_ino(ino) {
            match self.fetch_attr(path, ino) {
                Ok(attr) => reply.attr(&ttl, &attr),
                Err(_) => reply.error(ENOENT),
            }
        } else {
            reply.error(ENOENT);
        }
    }

    // 2. lookup: Gestisce la gerarchia percorsi
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let ttl = Duration::new(1, 0);
        
        let parent_path = match self.get_path_by_ino(parent) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };
        
        // Correzione E0277: usa &* per passare Cow<'_, str> a Path::join
        let child_name = name.to_string_lossy();
        let child_path = parent_path.join(&*child_name);
        let ino = self.get_ino_for_path(&child_path); 

        // Richiedi gli attributi al server
        match self.fetch_attr(&child_path, ino) {
            Ok(attr) => reply.entry(&ttl, &attr, 0),
            Err(_) => reply.error(ENOENT), // Risorsa non trovata
        }
    }

    // 3. readdir: Listare il percorso corretto
    fn readdir(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
        let path_to_list = match self.get_path_by_ino(ino) {
            Some(p) => p.to_string_lossy().to_string(),
            None => { reply.error(ENOENT); return; }
        };
        
        // Calcolo dell'inode del genitore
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
        
        // Chiamata all'API: GET /list/path/corretto
        if let Ok(resp) = self.client.get(format!("{}/list/{}", self.base_url, path_to_list)).send() {
            if let Ok(files) = resp.json::<Vec<String>>() {
                for name in files {
                    let full_child_path = self.get_path_by_ino(ino).unwrap().join(&name);
                    let file_ino = self.get_ino_for_path(&full_child_path);
                    
                    entries_to_add.push((file_ino, name)); 
                }
            }
        }
    
        // Aggiunta basata sull'offset
        for (i, (current_ino, name)) in entries_to_add.into_iter().enumerate().skip(offset as usize) {
             let offset_i64: i64 = i as i64 + 1;
             
             // Determina il tipo di file/directory in base al path e al nome
             let kind = if name == "." || name == ".." {
                 FileType::Directory
             } else { 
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
    
    // 4. read: Lettura standard (ancora inefficiente per file enormi)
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
    
    // 5. setattr: Truncate (PUT con offset 0)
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
        let path = match self.get_path_by_ino(ino) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };
        
        // Truncate (modifica della dimensione)
        if let Some(new_size) = _size {
            // Se la nuova dimensione è 0, invia PUT con body vuoto all'offset 0 (truncation)
            let url = format!("{}/files/{}?offset={}", self.base_url, path.to_string_lossy(), new_size);
            
            let _ = self.client.put(&url)
                .body(Vec::new()) // Invia un body vuoto
                .send();
        }

        let ttl = Duration::new(1, 0);
        match self.fetch_attr(path, ino) {
            Ok(attr) => reply.attr(&ttl, &attr),
            Err(_) => reply.error(ENOENT),
        }
    }

    // 6. write: Scrittura streaming con offset (Senza GET iniziale!)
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
        let path = match self.get_path_by_ino(ino) {
            Some(n) => n.to_string_lossy().to_string(),
            None => { reply.error(ENOENT); return; }
        };

        // Gestione O_APPEND: l'offset deve essere la dimensione corrente.
        const O_APPEND: i32 = 0x400; 
        if let Some(flags) = self.open_flags.lock().unwrap().get(&ino) {
            if *flags & O_APPEND != 0 {
                // Recupera la dimensione con HEAD (veloce)
                match self.fetch_attr(Path::new(&path), ino) {
                    Ok(attr) => offset = attr.size as i64,
                    Err(_) => { reply.error(EIO); return; }
                }
            }
        }
        
        // Scrittura diretta (PUT /files/<path>?offset=...)
        let url = format!("{}/files/{}?offset={}", self.base_url, path, offset);

        if self.client.put(&url).body(data.to_vec()).send().is_ok() {
            reply.written(data.len() as u32);
        } else {
            reply.error(libc::EIO);
        }
    }

    // 7. create: Creazione file vuoto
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
                let ttl = Duration::new(1, 0);
                if resp.status().as_u16() == 409 { // Conflict/Exists
                    reply.error(EEXIST);
                    return;
                }
                
                match self.fetch_attr(&full_path, ino) {
                    Ok(attr) => reply.created(&ttl, &attr, 0, 0, 0),
                    Err(_) => reply.error(EIO),
                }
            }
            Err(_) => reply.error(EIO),
        }
    }
    
    // 8. unlink (File delete)
    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let parent_path = match self.get_path_by_ino(parent) {
            Some(p) => p,
            None => { reply.error(ENOENT); return; }
        };
        let full_path = parent_path.join(name);
        let url = format!("{}/files/{}", self.base_url, full_path.to_string_lossy());

        match self.client.delete(&url).send() {
            Ok(resp) if resp.status().is_success() => {
                self.remove_entry_by_path(&full_path);
                reply.ok();
            }
            _ => reply.error(EIO),
        }
    }
    
    // 9. mkdir (Directory create)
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
                let ttl = Duration::new(1, 0);
                match self.fetch_attr(&full_path, ino) {
                    Ok(attr) => reply.entry(&ttl, &attr, 0),
                    Err(_) => reply.error(EIO),
                }
            }
            Ok(resp) if resp.status().as_u16() == 409 => reply.error(EEXIST),
            _ => reply.error(EIO),
        }
    }
    
    // 10. rmdir (Directory delete)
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
                    self.remove_entry_by_path(&full_path);
                    reply.ok();
                } else if resp.status().as_u16() == 409 { // Directory not empty from server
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

    if !std::path::Path::new(&mountpoint).exists() {
        fs::create_dir_all(&mountpoint).expect("Errore creando mountpoint");
    }

    println!("Provo a montare il filesystem su {}", mountpoint);

    let mountpoint_ctrlc = mountpoint.clone();

    ctrlc::set_handler(move || {
        println!("\nRicevuto Ctrl+C! Smonto il filesystem (lazy)...");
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