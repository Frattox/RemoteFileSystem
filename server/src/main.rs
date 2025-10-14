use tiny_http::{Server, Response, Method};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::io::Read;

fn main() {
    let server = Server::http("0.0.0.0:8080").unwrap();
    println!("Server listening on http://0.0.0.0:8080");

    // Storage condiviso dei file in memoria
    let files: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    {
        let mut f = files.lock().unwrap();
        f.insert("file1.txt".to_string(), "Contenuto iniziale 1\n".to_string());
        f.insert("file2.txt".to_string(), "Contenuto iniziale 2\n".to_string());
    }

    for mut request in server.incoming_requests() {
        let files = Arc::clone(&files);
        let url = request.url().to_string();
        let method = request.method();

        println!("Received request: {} {}", method, url);

        // GET /list/<path>
        if *method == Method::Get && url.starts_with("/list/") {
            let files_guard = files.lock().unwrap();
            let list: Vec<String> = files_guard.keys().cloned().collect();
            let response = Response::from_string(serde_json::to_string(&list).unwrap())
                .with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
            request.respond(response).unwrap();
        }
        // GET /files/<nome>
        else if *method == Method::Get && url.starts_with("/files/") {
            let name = url.trim_start_matches("/files/").to_string();
            let files_guard = files.lock().unwrap();
            let content = files_guard.get(&name).cloned().unwrap_or_default();
            let response = Response::from_string(content);
            request.respond(response).unwrap();
        }
        // PUT /files/<nome>
        else if *method == Method::Put && url.starts_with("/files/") {
            let name = url.trim_start_matches("/files/").to_string();
            let mut content_bytes = Vec::new();
            request.as_reader().read_to_end(&mut content_bytes).unwrap();
            let content = String::from_utf8_lossy(&content_bytes).to_string();
            files.lock().unwrap().insert(name, content);
            let response = Response::from_string("OK");
            request.respond(response).unwrap();
        }
        else {
            let response = Response::from_string("Not Found").with_status_code(404);
            request.respond(response).unwrap();
        }
    }
}