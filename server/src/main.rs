use tiny_http::{Server, Response, Method, Header, Request}; // AGGIUNTO Request
use std::path::{Path, PathBuf};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, OpenOptionsExt, MetadataExt, PermissionsExt}; // AGGIUNTO PermissionsExt
use std::time::{SystemTime, UNIX_EPOCH, Duration}; // AGGIUNTO Duration
use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use serde_json; // Importazione necessaria per la serializzazione JSON
extern crate filetime; // Necessario per impostare mtime
use std::fs::Permissions; // Necessario per PermissionsExt::from_mode

// --- STRUTTURE METADATI ---

#[derive(Debug, Serialize, Deserialize)] // Aggiunto Deserialize per SetAttrRequest
struct FileMeta {
    kind: String, // "file" o "dir"
    size: u64,
    mtime_secs: u64,
    permissions: u32,
    uid: u32,
    gid: u32,
}

// NUOVO: Struct per ricevere le modifiche agli attributi (da setattr)
#[derive(Debug, Deserialize)]
struct SetAttrRequest {
    mode: Option<u32>,
    mtime_secs: Option<u64>,
}

impl FileMeta {
    // CORREZIONE: Accetta &std::fs::Metadata (la struct), non il trait MetadataExt.
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        
        let mtime_secs = metadata.modified()
            .unwrap_or(SystemTime::now())
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        FileMeta {
            kind: if metadata.is_dir() { "dir".to_string() } else { "file".to_string() },
            size: metadata.len(),
            mtime_secs,
            permissions: metadata.mode(), // Funziona grazie a MetadataExt
            uid: metadata.uid(), // Funziona grazie a MetadataExt
            gid: metadata.gid(), // Funziona grazie a MetadataExt
        }
    }
}

const STORAGE_ROOT: &str = "./remote_storage";

// --- FUNZIONI UTILITY ---

fn get_real_path(url_path: &str) -> PathBuf {
    let clean_path = url_path.trim_matches('/');
    PathBuf::from(STORAGE_ROOT).join(clean_path)
}

fn extract_offset(url: &str) -> usize {
    url.split('?')
        .nth(1)
        .unwrap_or("")
        .split('&')
        .find(|p| p.starts_with("offset="))
        .and_then(|p| p.split('=').nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

// NOTA: La firma usa tiny_http::Request
fn respond_error(request: Request, status_code: u16, message: &str) {
    let response = Response::from_string(message.to_string())
        .with_status_code(status_code);
    let _ = request.respond(response);
}

// Funzione per rispondere con JSON
fn respond_json<T: Serialize>(request: Request, data: &T) {
    let json_data = match serde_json::to_string(data) {
        Ok(j) => j,
        Err(e) => {
            respond_error(request, 500, &format!("JSON Serialization failed: {}", e));
            return;
        }
    };
    
    let response = Response::from_string(json_data)
        .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
    let _ = request.respond(response);
}


fn main() {
    let _ = fs::remove_dir_all(STORAGE_ROOT); 
    fs::create_dir_all(STORAGE_ROOT).expect("Errore creando la root di storage.");
    
    // Inizializzazione: Fissa un mtime nel passato per testare la persistenza
    let file1_path = get_real_path("file1.txt");
    let _ = fs::write(&file1_path, "Contenuto iniziale 1\n");
    let past_time = SystemTime::now() - Duration::from_secs(3600 * 10); // 10 ore fa
    let _ = filetime::set_file_mtime(&file1_path, filetime::FileTime::from_system_time(past_time));
    
    let _ = fs::create_dir(get_real_path("cartella_esempio"));
    
    let server = Server::http("0.0.0.0:8080").unwrap();
    println!("Server listening on http://0.0.0.0:8080. Storage at: {}", STORAGE_ROOT);

    for mut request in server.incoming_requests() {
        let url = request.url().to_string();
        let method = request.method();
        
        println!("Received request: {} {}", method, url);
        let _ = io::stdout().flush(); 
        
        let mut parts = url.strip_prefix('/').unwrap_or("").splitn(2, '/');
        let operation = parts.next().unwrap_or("");
        let path_with_query = parts.next().unwrap_or("");
        let path = path_with_query.split('?').next().unwrap_or(path_with_query);

        // --- ENDPOINT: GET /attr/<path> (RISOLVE IL PROBLEMA MTIME) ---
        if *method == Method::Get && operation == "attr" {
            let real_path = get_real_path(path);
            match fs::metadata(&real_path) {
                Ok(metadata) => {
                    let file_meta = FileMeta::from_metadata(&metadata);
                    respond_json(request, &file_meta);
                }
                Err(_) => {
                    respond_error(request, 404, "Resource not found");
                }
            }
        }
        
        // --- ENDPOINT: POST /setattr/<path> (PERMESSI/MOMENTO) ---
        else if *method == Method::Post && operation == "setattr" {
            let real_path = get_real_path(path);
            
            let mut body_str = String::new();
            if request.as_reader().read_to_string(&mut body_str).is_err() {
                respond_error(request, 400, "Failed to read request body");
                continue;
            }

            let req_data: SetAttrRequest = match serde_json::from_str(&body_str) {
                Ok(data) => data,
                Err(_) => {
                    respond_error(request, 400, "Invalid JSON payload");
                    continue;
                }
            };

            // 1. Imposta i permessi (mode)
            if let Some(mode) = req_data.mode {
                // PermissionsExt::from_mode è ora visibile
                if let Err(_) = fs::set_permissions(&real_path, Permissions::from_mode(mode)) {
                    respond_error(request, 500, "Failed to set permissions");
                    continue;
                }
            }
            
            // 2. Imposta mtime
            if let Some(mtime_secs) = req_data.mtime_secs {
                let mtime = UNIX_EPOCH + Duration::from_secs(mtime_secs);
                let _ = filetime::set_file_mtime(&real_path, filetime::FileTime::from_system_time(mtime));
            }
            
            let _ = request.respond(Response::from_string("OK").with_status_code(200));
        }

        // --- ENDPOINT: GET /list/<path> ---
        else if *method == Method::Get && operation == "list" {
            let real_path = get_real_path(path);
            let mut list: Vec<String> = Vec::new();

            if let Ok(entries) = fs::read_dir(real_path) {
                for entry in entries.filter_map(Result::ok) {
                    list.push(entry.file_name().to_string_lossy().to_string());
                }
                respond_json(request, &list);
            } else {
                respond_error(request, 404, "Directory not found or read error");
            }
        }
        
        // --- ENDPOINT: HEAD /files/<path> ---
        else if *method == Method::Head && operation == "files" {
            let real_path = get_real_path(path);
            if let Ok(metadata) = fs::metadata(&real_path) {
                let size = metadata.len();
                let content_length_header = Header::from_bytes(&b"Content-Length"[..], size.to_string().as_bytes()).unwrap();

                let response = Response::from_data(Vec::new())
                    .with_status_code(200)
                    .with_header(content_length_header);
                let _ = request.respond(response);
            } else {
                respond_error(request, 404, "File not found");
            }
        }

        // --- ENDPOINT: GET /files/<path> (Range Read) ---
        else if *method == Method::Get && operation == "files" {
            let real_path = get_real_path(path);
            let metadata = match fs::metadata(&real_path) { Ok(m) => m, Err(_) => { respond_error(request, 404, "File not found"); continue; } };
            let file_size = metadata.len();

            let mut range_start: u64 = 0;
            let mut range_end: u64 = file_size.saturating_sub(1); 
            let mut is_partial = false;
            
            for header in request.headers() {
                if header.field.equiv("Range") {
                    if let Some(range_str) = header.value.as_str().strip_prefix("bytes=") {
                        let parts: Vec<&str> = range_str.split('-').collect();
                        if let Some(start) = parts.get(0).and_then(|s| s.parse::<u64>().ok()) { range_start = start; }
                        if let Some(end) = parts.get(1).and_then(|s| if !s.is_empty() { s.parse::<u64>().ok() } else { None }) {
                            range_end = end.min(file_size.saturating_sub(1));
                        }
                        is_partial = true;
                    }
                }
            }

            if range_end < range_start { 
                if file_size == 0 && range_start == 0 {
                    let response = Response::from_data(Vec::new()).with_status_code(200);
                    let _ = request.respond(response);
                    continue;
                }
                respond_error(request, 416, "Invalid Range"); continue; 
            }
            
            let read_len = (range_end - range_start + 1) as usize;
            let mut buffer = vec![0; read_len];
            let mut file = match File::open(&real_path) { Ok(f) => f, Err(_) => { respond_error(request, 404, "File not found"); continue; } };
            if let Err(_) = file.seek(SeekFrom::Start(range_start)) { respond_error(request, 500, "Seek failed"); continue; }
            if let Err(_) = file.read_exact(&mut buffer) { respond_error(request, 500, "Read failed"); continue; }

            let mut response = Response::from_data(buffer);
            let ext = real_path.extension().and_then(|s| s.to_str()).unwrap_or("");
            let content_type = match ext { "pdf" => "application/pdf", "txt" => "text/plain", "json" => "application/json", _ => "application/octet-stream", };
            response = response.with_header(Header::from_bytes("Content-Type", content_type.as_bytes()).unwrap());
            if ext == "pdf" { response = response.with_header(Header::from_bytes( "Content-Disposition", format!("inline; filename=\"{}\"", real_path.file_name().unwrap().to_string_lossy()).as_bytes() ).unwrap()); }
            
            if is_partial {
                let content_range_value = format!("bytes {}-{}/{}", range_start, range_end, file_size);
                response = response.with_status_code(206).with_header(Header::from_bytes("Content-Range", content_range_value.as_bytes()).unwrap());
            } else {
                response = response.with_status_code(200);
            }
            response = response.with_header(Header::from_bytes("Content-Length", read_len.to_string().as_bytes()).unwrap());
            let _ = request.respond(response);
        }

        // --- ENDPOINT: PUT /files/<path> (Write/Truncate) ---
        else if *method == Method::Put && operation == "files" {
            let real_path = get_real_path(path);
            let offset = extract_offset(&path_with_query);

            let mut content_bytes = Vec::new();
            if request.as_reader().read_to_end(&mut content_bytes).is_err() {
                respond_error(request, 500, "Failed to read request body");
                continue;
            }

            // Gestione Truncate/Set_len (usata da setattr)
            if content_bytes.is_empty() {
                 let mut file = match OpenOptions::new().write(true).create(true).open(&real_path) {
                    Ok(f) => f,
                    Err(_) => { respond_error(request, 500, "Failed to open file for truncate"); continue; }
                };
                
                if let Err(_) = file.set_len(offset as u64) {
                    respond_error(request, 500, "Failed to truncate file");
                    continue;
                }
                
                let _ = request.respond(Response::from_string("Truncated").with_status_code(200));
                continue;
            }
            
            // Logica di scrittura a offset
            let file = match OpenOptions::new().write(true).create(true).open(&real_path) {
                Ok(f) => f,
                Err(_) => { respond_error(request, 500, "Failed to open file"); continue; }
            };

            let current_size = file.metadata().map(|m| m.len()).unwrap_or(0);
            if offset as u64 > current_size {
                if let Err(_) = file.set_len(offset as u64) {
                    respond_error(request, 500, "Failed to extend file");
                    continue;
                }
            }

            match file.write_at(&content_bytes, offset as u64) {
                Ok(written) => {
                    let _ = request.respond(Response::from_string("OK").with_status_code(200));
                }
                Err(_) => respond_error(request, 500, "Write at offset failed"),
            }
        }

        // --- ENDPOINT: DELETE /files/<path> ---
        else if *method == Method::Delete && operation == "files" {
            let real_path = get_real_path(path);
            
            let result = if real_path.is_dir() {
                fs::remove_dir(real_path)
            } else {
                fs::remove_file(real_path)
            };
            
            match result {
                Ok(_) => {
                    let _ = request.respond(Response::from_string("Deleted").with_status_code(200));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => respond_error(request, 404, "Resource not found"),
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => respond_error(request, 409, "Directory not empty"),
                Err(_) => respond_error(request, 500, "Deletion failed"),
            }
        }

        // --- ENDPOINT: POST /mkdir/<path> ---
        else if *method == Method::Post && operation == "mkdir" {
            let real_path = get_real_path(path);
            
            match fs::create_dir(&real_path) {
                Ok(_) => {
                    let _ = request.respond(Response::from_string("Created").with_status_code(201));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    respond_error(request, 409, "Directory already exists");
                }
                Err(_) => respond_error(request, 500, "Failed to create directory"),
            }
        }

        // --- ENDPOINT: POST /rename/<old>/<new> ---
        else if *method == Method::Post && operation == "rename" {
            let mut paths = path.splitn(2, '/');
            let old_path_str = paths.next().unwrap_or("");
            let new_path_str = paths.next().unwrap_or("");
            
            let real_old = get_real_path(old_path_str);
            let real_new = get_real_path(new_path_str);

            match fs::rename(real_old, real_new) {
                Ok(_) => {
                    let _ = request.respond(Response::from_string("Renamed").with_status_code(200));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => respond_error(request, 404, "Source not found"),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => respond_error(request, 409, "Target already exists"),
                Err(_) => respond_error(request, 500, "Rename failed"),
            }
        }
        
        // --- Fallback ---
        else {
            respond_error(request, 404, "Not Found");
        }
    }
}