use tiny_http::{Server, Response, Method, Header};
use std::path::{Path, PathBuf};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write, Seek, SeekFrom};
use std::os::unix::fs::FileExt; 
use std::os::unix::fs::OpenOptionsExt; 
use std::time::SystemTime;
use std::collections::HashMap;

const STORAGE_ROOT: &str = "./remote_storage";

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

fn respond_error(request: tiny_http::Request, status_code: u16, message: &str) {
    let response = Response::from_string(message.to_string())
        .with_status_code(status_code);
    let _ = request.respond(response);
}

fn main() {
    let _ = fs::remove_dir_all(STORAGE_ROOT); 
    fs::create_dir_all(STORAGE_ROOT).expect("Errore creando la root di storage.");
    
    let _ = fs::write(get_real_path("file1.txt"), "Contenuto iniziale 1\n");
    let _ = fs::create_dir(get_real_path("cartella_esempio"));
    
    let server = Server::http("0.0.0.0:8080").unwrap();
    println!("Server listening on http://0.0.0.0:8080. Storage at: {}", STORAGE_ROOT);

    for mut request in server.incoming_requests() {
        let url = request.url().to_string();
        let method = request.method();
        
        println!("Received request: {} {}", method, url);
        let _ = io::stdout().flush(); 
        
        let path_start = url.find('/').unwrap_or(0) + 1;
        let req_path = &url[path_start..];
        
        let mut parts = req_path.splitn(2, '/');
        let operation = parts.next().unwrap_or("");
        let path_with_query = parts.next().unwrap_or("");
        let path = path_with_query.split('?').next().unwrap_or(path_with_query);
        
        if *method == Method::Get && operation == "list" {
            let real_path = get_real_path(path);
            let mut list: Vec<String> = Vec::new();

            if let Ok(entries) = fs::read_dir(real_path) {
                for entry in entries.filter_map(Result::ok) {
                    list.push(entry.file_name().to_string_lossy().to_string());
                }
                let response = Response::from_string(serde_json::to_string(&list).unwrap())
                    .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
                let _ = request.respond(response);
            } else {
                respond_error(request, 404, "Directory not found or read error");
            }
        }
        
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

        else if *method == Method::Get && operation == "files" {
            let real_path = get_real_path(path);
            match fs::read(&real_path) {
                Ok(content) => {
                    let response = Response::from_data(content);
                    let _ = request.respond(response);
                }
                Err(_) => respond_error(request, 404, "File not found or read error"),
            }
        }

        else if *method == Method::Put && operation == "files" {
            let real_path = get_real_path(path);
            let offset = extract_offset(&path_with_query);

            let mut content_bytes = Vec::new();
            let _ = request.as_reader().read_to_end(&mut content_bytes);
            
            match OpenOptions::new().write(true).create(true).open(&real_path) {
                Ok(file) => {
                    match file.write_at(&content_bytes, offset as u64) {
                        Ok(_) => {
                            let _ = request.respond(Response::from_string("OK").with_status_code(200));
                        }
                        Err(_) => respond_error(request, 500, "Write at offset failed"),
                    }
                }
                Err(_) => respond_error(request, 500, "Failed to open file for writing"),
            }
        }
        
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

        else if *method == Method::Post && operation == "rename" {
            // Il path qui è "old_path/new_path"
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
        
        else {
            respond_error(request, 404, "Not Found");
        }
    }
}