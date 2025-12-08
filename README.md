# Rust Remote File System (FUSE + REST)

Un sistema di file system remoto implementato in **Rust** che permette di montare localmente una cartella remota e interagire con essa in modo trasparente.

Il progetto è composto da un **Client FUSE** (che si interfaccia con il kernel Linux) e un **Server RESTful** (che gestisce lo storage fisico), garantendo persistenza dei dati, streaming di file di grandi dimensioni e sincronizzazione dei metadati (timestamp e permessi).

---

## Funzionalità Principali

* **Mountpoint Locale:** Integrazione trasparente con il file system Linux tramite FUSE (`fuser`).
* **Architettura Client-Server:** Comunicazione stateless tramite protocollo HTTP REST.
* **Operazioni CRUD:** Supporto completo per creazione, lettura, scrittura, rinomina ed eliminazione di file e directory.
* **Persistenza Metadati:** Gestione avanzata di **mtime** (data modifica), permessi e dimensioni tramite endpoint dedicati (`/attr` e `/setattr`).
* **Supporto Large Files:** Lettura e scrittura in streaming (supporto header `Range` e scrittura a offset) per gestire file di grandi dimensioni senza caricarli interamente in RAM.
* **Caching Intelligente:** Cache LRU lato client per i metadati con invalidazione automatica alla scrittura.
* **Modalità Demone:** Il client viene eseguito come processo background (daemon) con gestione graceful dello shutdown (`Ctrl+C` / `SIGINT`).

---

## Architettura

Il sistema è diviso in due crate Rust distinti:

1.  **Client (`/client`):**
    * Usa `fuser` per implementare le syscall del kernel
    * Gestisce la cache locale.
    * Traduce le operazioni FUSE in richieste HTTP verso il server.
    * Gira come demone in background.

2.  **Server (`/server`):**
    * Usa `tiny_http` per ascoltare richieste HTTP generate dal client.
    * Esegue operazioni fisiche sul disco nella cartella `./remote_storage`.

---

### Prerequisiti

* **Rust & Cargo:** [Installazione](https://www.rust-lang.org/tools/install)
* **Librerie di sistema:** `libfuse3-dev` (o `libfuse-dev` a seconda della distro Linux).
    * Ubuntu/Debian: `sudo apt install libfuse3-dev pkg-config`

### Compilazione

Compila entrambi i progetti dalla root:

```bash
# Compila il Server
cd server
cargo build --release

# Compila il Client
cd ../client
cargo build --release
