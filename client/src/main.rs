use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, 
    ReplyData, ReplyDirectory, ReplyEntry, Request, ReplyOpen,
    TimeOrNow, ReplyWrite
};
use fuser::ReplyCreate;
use libc::ENOENT;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::time::{Duration, SystemTime};
use std::convert::TryInto;

use std::fs;
use ctrlc;
use std::process::Command;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}, Mutex};

#[derive(Debug, Deserialize)]
struct FileList(Vec<String>);

struct RemoteFS {
    client: Client,
    base_url: String,
    ino_map: HashMap<String, u64>, // nome file -> inode
    next_ino: u64,
    open_flags: Mutex<HashMap<u64, i32>>, // inode -> flags aperti
}

impl RemoteFS {
    fn new(base_url: &str) -> Self {
        Self {
            client: Client::new(),
            base_url: base_url.to_string(),
            ino_map: HashMap::new(),
            next_ino: 2, // 1 = radice
            open_flags: Mutex::new(HashMap::new()),
        }
    }

    fn get_ino(&mut self, name: &str) -> u64 {
        if let Some(&ino) = self.ino_map.get(name) {
            ino
        } else {
            let ino = self.next_ino;
            self.next_ino += 1;
            self.ino_map.insert(name.to_string(), ino);
            ino
        }
    }

    fn get_attr_for_ino(&self, ino: u64) -> FileAttr {
        if ino == 1 {
            FileAttr {
                ino,
                size: 0,
                blocks: 0,
                atime: SystemTime::now(),
                mtime: SystemTime::now(),
                ctime: SystemTime::now(),
                crtime: SystemTime::now(),
                kind: FileType::Directory,
                perm: 0o755,
                nlink: 2,
                uid: 1000,
                gid: 1000,
                rdev: 0,
                flags: 0,
                blksize: 512,
            }
        } else {
            let size = self
                .get_name_by_ino(ino)
                .and_then(|name| {
                    self.client
                        .get(format!("{}/files/{}", self.base_url, name))
                        .send()
                        .ok()
                        .and_then(|r| r.bytes().ok())
                        .map(|b| b.len() as u64)
                })
                .unwrap_or(1024);

            FileAttr {
                ino,
                size,
                blocks: 1,
                atime: SystemTime::now(),
                mtime: SystemTime::now(),
                ctime: SystemTime::now(),
                crtime: SystemTime::now(),
                kind: FileType::RegularFile,
                perm: 0o666,
                nlink: 1,
                uid: 1000,
                gid: 1000,
                rdev: 0,
                flags: 0,
                blksize: 512,
            }
        }
    }

    fn get_name_by_ino(&self, ino: u64) -> Option<String> {
        self.ino_map.iter().find(|(_, &v)| v == ino).map(|(k, _)| k.clone())
    }
}

impl Filesystem for RemoteFS {
    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let ttl = Duration::new(1, 0);
        let attr = if ino == 1 {
            FileAttr {
                ino,
                size: 0,
                blocks: 0,
                atime: SystemTime::now(),
                mtime: SystemTime::now(),
                ctime: SystemTime::now(),
                crtime: SystemTime::now(),
                kind: FileType::Directory,
                perm: 0o755,
                nlink: 2,
                uid: 1000,
                gid: 1000,
                rdev: 0,
                flags: 0,
                blksize: 512,
            }
        } else {
            FileAttr {
                ino,
                size: 1024, // temporaneo, si può aggiornare leggendo info dal server
                blocks: 1,
                atime: SystemTime::now(),
                mtime: SystemTime::now(),
                ctime: SystemTime::now(),
                crtime: SystemTime::now(),
                kind: FileType::RegularFile,
                perm: 0o644,
                nlink: 1,
                uid: 1000,
                gid: 1000,
                rdev: 0,
                flags: 0,
                blksize: 512,
            }
        };
        reply.attr(&ttl, &attr);
    }

    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        if parent != 1 {
            reply.error(ENOENT);
            return;
        }

        let name_str = name.to_str().unwrap_or("");
        let ino = self.get_ino(name_str);

        let ttl = Duration::new(1, 0);
        let attr = FileAttr {
            ino,
            size: 1024,
            blocks: 1,
            atime: SystemTime::now(),
            mtime: SystemTime::now(),
            ctime: SystemTime::now(),
            crtime: SystemTime::now(),
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 1,
            uid: 1000,
            gid: 1000,
            rdev: 0,
            flags: 0,
            blksize: 512,
        };
        reply.entry(&ttl, &attr, 0);
    }

    fn readdir(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
        if ino != 1 {
            reply.error(ENOENT);
            return;
        }

        if offset == 0 {
            let _ = reply.add(1, 1, FileType::Directory, ".");
            let _ = reply.add(1, 2, FileType::Directory, "..");

            if let Ok(resp) = self.client.get(format!("{}/list/", self.base_url)).send() {
                if let Ok(files) = resp.json::<Vec<String>>() {
                    for name in files {
                        let file_ino = self.get_ino(&name);
                        // 🔹 conversione u64 -> i64 per offset
                        let offset_i64: i64 = file_ino.try_into().unwrap();
                        let _ = reply.add(file_ino, offset_i64, FileType::RegularFile, name);
                    }
                }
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
        if let Some(name) = self.get_name_by_ino(ino) {
            // Prendi contenuto reale dal server
            if let Ok(resp) = self.client.get(format!("{}/files/{}", self.base_url, name))
                .send()
                .and_then(|r| r.bytes())
            {
                let content = resp.as_ref();
                let start = offset as usize;
                if start >= content.len() {
                    // Offset oltre la fine
                    reply.data(&[]);
                    return;
                }
                let end = std::cmp::min(start + size as usize, content.len());
                reply.data(&content[start..end]);
            } else {
                reply.error(libc::EIO);
            }
        } else {
            reply.error(ENOENT);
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
        if let Some(name) = self.get_name_by_ino(ino) {
            // Se c'è _size, trunciamo il contenuto sul server
            if let Some(new_size) = _size {
                let mut content = self.client
                    .get(format!("{}/files/{}", self.base_url, name))
                    .send().ok()
                    .and_then(|r| r.bytes().ok())
                    .map(|b| b.to_vec())
                    .unwrap_or_default();

                content.resize(new_size as usize, 0); // Truncate o espandi con zeri

                let _ = self.client.put(format!("{}/files/{}", self.base_url, name))
                    .body(content)
                    .send();
            }
        }

        // Risposta standard
        let ttl = Duration::new(1, 0);
        reply.attr(&ttl, &self.get_attr_for_ino(ino));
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
        let name = match self.get_name_by_ino(ino) {
            Some(n) => n,
            None => {
                reply.error(ENOENT);
                return;
            }
        };

        // Contenuto corrente
        let mut content = self.client.get(format!("{}/files/{}", self.base_url, name))
            .send().ok()
            .and_then(|r| r.bytes().ok())
            .map(|b| b.to_vec())
            .unwrap_or_default();

        // Se il file è aperto in append, posizioniamo offset alla fine
        let flags = *self.open_flags.lock().unwrap().get(&ino).unwrap_or(&0);
        const O_APPEND: i32 = 0x400; // flag di append in Linux
        if flags & O_APPEND != 0 {
            offset = content.len() as i64;
        }

        let offset_usize = offset as usize;
        if content.len() < offset_usize + data.len() {
            content.resize(offset_usize + data.len(), 0);
        }
        content[offset_usize..offset_usize + data.len()].copy_from_slice(data);

        if self.client.put(format!("{}/files/{}", self.base_url, name))
            .body(content)
            .send()
            .is_ok()
        {
            reply.written(data.len() as u32);
        } else {
            eprintln!("Errore scrittura file {}", name);
            reply.error(libc::EIO);
        }
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        if parent != 1 {
            reply.error(ENOENT);
            return;
        }

        let name_str = name.to_str().unwrap_or("").to_string();
        let ino = self.get_ino(&name_str);

        // Crea un file vuoto sul server
        match self
            .client
            .put(format!("{}/files/{}", self.base_url, name_str))
            .body("")
            .send()
        {
            Ok(_) => {
                let ttl = Duration::new(1, 0);
                let attr = FileAttr {
                    ino,
                    size: 0,
                    blocks: 1,
                    atime: SystemTime::now(),
                    mtime: SystemTime::now(),
                    ctime: SystemTime::now(),
                    crtime: SystemTime::now(),
                    kind: FileType::RegularFile,
                    //perm: mode as u16,
                    perm: 0o666, //così tutti possono scrivere
                    nlink: 1,
                    uid: 1000,
                    gid: 1000,
                    rdev: 0,
                    flags: 0,
                    blksize: 512,
                };
                reply.created(&ttl, &attr, 0, 0, 0);
            }
            Err(e) => {
                eprintln!("Errore creando file remoto {}: {}", name_str, e);
                reply.error(libc::EIO);
            }
        }
    }

    // Open: restituisce un handle non-zero per permettere scrittura
    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        self.open_flags.lock().unwrap().insert(ino, flags);
        reply.opened(1, 0); // handle fisso, per semplicità
    }

    fn destroy(&mut self) {
        println!("Filesystem smontato correttamente");
    }
}

fn main() {
    // Mountpoint in home
    let home_dir = std::env::var("HOME").expect("HOME environment variable not set");
    let mountpoint = format!("{}/remote-fs", home_dir);

    if !std::path::Path::new(&mountpoint).exists() {
        fs::create_dir_all(&mountpoint).expect("Errore creando mountpoint");
    }

    println!("Provo a montare il filesystem su {}", mountpoint);

    // Clona per Ctrl+C
    let mountpoint_ctrlc = mountpoint.clone();
    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();
    ctrlc::set_handler(move || {
        println!("\nRicevuto Ctrl+C! Smonto il filesystem...");
        let _ = Command::new("fusermount")
            .arg("-u")
            .arg(&mountpoint_ctrlc)
            .status();
        r.store(false, Ordering::SeqCst);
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

