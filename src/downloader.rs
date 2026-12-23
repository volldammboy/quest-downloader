//! Gestor de descargas con hilos: progreso, pausa, reanudación y cancelado.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};
use std::time::Duration;

/// Descargas simultáneas como máximo (el resto espera en cola).
const MAX_ACTIVE: usize = 3;
/// Reintentos automáticos reanudando por Range tras un corte de red.
const MAX_RETRIES: u32 = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Si la conexión no entrega datos en este tiempo se considera colgada.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobStatus {
    Queued,
    Downloading,
    Paused,
    Done,
    Error,
    Cancelled,
}

impl JobStatus {
    pub fn label(&self) -> String {
        let lang = &crate::cur_lang();
        crate::tr(
            lang,
            match self {
                JobStatus::Queued => "en cola",
                JobStatus::Downloading => "descargando",
                JobStatus::Paused => "pausada",
                JobStatus::Done => "hecha",
                JobStatus::Error => "error",
                JobStatus::Cancelled => "cancelada",
            },
        )
    }
}

pub struct JobSnapshot {
    pub id: String,
    pub name: String,
    pub done: u64,
    pub total: u64,
    pub status: JobStatus,
    pub error: String,
    pub dest: PathBuf,
}

struct JobInner {
    id: String,
    name: String,
    url: String,
    dest: PathBuf,
    total: Mutex<u64>,
    done: Mutex<u64>,
    status: Mutex<JobStatus>,
    error: Mutex<String>,
    paused: AtomicBool,
    cancelled: AtomicBool,
}

pub struct DownloadManager {
    jobs: Mutex<HashMap<String, Arc<JobInner>>>,
    order: Mutex<Vec<String>>,
    client: reqwest::Client,
    rt: tokio::runtime::Runtime,
    next: Mutex<u64>,
    active: Mutex<usize>,
    slot_cv: Condvar,
}

impl DownloadManager {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            order: Mutex::new(vec![]),
            client: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
                .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
                .build()
                .expect("http client"),
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(MAX_ACTIVE)
                .enable_io()
                .enable_time()
                .build()
                .expect("tokio runtime"),
            next: Mutex::new(0),
            active: Mutex::new(0),
            slot_cv: Condvar::new(),
        }
    }

    pub fn add(&self, this: &Arc<Self>, name: String, url: String, dest: PathBuf) -> String {
        let mut n = self.next.lock().unwrap();
        *n += 1;
        let id = format!("j{n}");
        let job = Arc::new(JobInner {
            id: id.clone(),
            name,
            url,
            dest,
            total: Mutex::new(0),
            done: Mutex::new(0),
            status: Mutex::new(JobStatus::Queued),
            error: Mutex::new(String::new()),
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        });
        self.jobs.lock().unwrap().insert(id.clone(), job.clone());
        self.order.lock().unwrap().push(id.clone());
        let mgr = Arc::clone(this);
        std::thread::spawn(move || Self::work(&mgr, job));
        id
    }

    pub fn pause(&self, id: &str) {
        if let Some(j) = self.jobs.lock().unwrap().get(id) {
            if *j.status.lock().unwrap() == JobStatus::Downloading {
                j.paused.store(true, Ordering::SeqCst);
                *j.status.lock().unwrap() = JobStatus::Paused;
            }
        }
    }

    /// Relanza el worker de un trabajo pausado/con error (reanuda por Range).
    pub fn resume_with(this: &Arc<Self>, id: &str) {
        let job = this.jobs.lock().unwrap().get(id).cloned();
        if let Some(j) = job {
            let st = *j.status.lock().unwrap();
            if st == JobStatus::Paused || st == JobStatus::Error {
                j.paused.store(false, Ordering::SeqCst);
                j.cancelled.store(false, Ordering::SeqCst);
                *j.status.lock().unwrap() = JobStatus::Queued;
                let mgr = Arc::clone(this);
                std::thread::spawn(move || Self::work(&mgr, j));
            }
        }
    }

    pub fn cancel(&self, id: &str) {
        let mut woke = false;
        if let Some(j) = self.jobs.lock().unwrap().get(id) {
            j.cancelled.store(true, Ordering::SeqCst);
            j.paused.store(false, Ordering::SeqCst);
            let st = *j.status.lock().unwrap();
            if matches!(
                st,
                JobStatus::Queued | JobStatus::Downloading | JobStatus::Paused | JobStatus::Error
            ) {
                *j.status.lock().unwrap() = JobStatus::Cancelled;
                woke = true;
            }
        }
        if woke {
            self.slot_cv.notify_all();
        }
    }

    pub fn snapshot(&self) -> Vec<JobSnapshot> {
        let jobs = self.jobs.lock().unwrap();
        let order = self.order.lock().unwrap();
        order
            .iter()
            .filter_map(|id| jobs.get(id))
            .map(|j| JobSnapshot {
                id: j.id.clone(),
                name: j.name.clone(),
                done: *j.done.lock().unwrap(),
                total: *j.total.lock().unwrap(),
                status: *j.status.lock().unwrap(),
                error: j.error.lock().unwrap().clone(),
                dest: j.dest.clone(),
            })
            .collect()
    }

    fn work(mgr: &Arc<Self>, job: Arc<JobInner>) {
        if job.cancelled.load(Ordering::SeqCst) {
            return;
        }
        // Turno de descarga: máximo MAX_ACTIVE a la vez.
        {
            let mut active = mgr.active.lock().unwrap();
            while *active >= MAX_ACTIVE
                && !job.cancelled.load(Ordering::SeqCst)
                && !job.paused.load(Ordering::SeqCst)
            {
                active = mgr.slot_cv.wait(active).unwrap();
            }
            if job.cancelled.load(Ordering::SeqCst) {
                *job.status.lock().unwrap() = JobStatus::Cancelled;
                return;
            }
            if job.paused.load(Ordering::SeqCst) {
                *job.status.lock().unwrap() = JobStatus::Paused;
                return;
            }
            *active += 1;
        }
        *job.status.lock().unwrap() = JobStatus::Downloading;
        let res = mgr.rt.block_on(Self::fetch(&mgr.client, &job));
        {
            let mut active = mgr.active.lock().unwrap();
            *active = active.saturating_sub(1);
            mgr.slot_cv.notify_one();
        }
        match res {
            Ok(()) => {
                *job.status.lock().unwrap() = JobStatus::Done;
            }
            Err(FetchFail::Paused) => {
                if job.cancelled.load(Ordering::SeqCst) {
                    *job.status.lock().unwrap() = JobStatus::Cancelled;
                } else {
                    *job.status.lock().unwrap() = JobStatus::Paused;
                }
            }
            Err(FetchFail::Cancelled) => {
                *job.status.lock().unwrap() = JobStatus::Cancelled;
            }
            Err(FetchFail::Error(e)) | Err(FetchFail::Retry(e)) => {
                *job.error.lock().unwrap() = e;
                *job.status.lock().unwrap() = JobStatus::Error;
            }
        }
    }

    /// Descarga con reintentos: ante un corte o atasco de red se relanza
    /// reanudando desde el `.part` (Range), sin perder lo ya descargado.
    async fn fetch(client: &reqwest::Client, job: &Arc<JobInner>) -> Result<(), FetchFail> {
        let mut attempt: u32 = 0;
        loop {
            match Self::fetch_once(client, job).await {
                Err(FetchFail::Retry(e)) => {
                    if job.cancelled.load(Ordering::SeqCst) {
                        return Err(FetchFail::Cancelled);
                    }
                    if job.paused.load(Ordering::SeqCst) {
                        return Err(FetchFail::Paused);
                    }
                    attempt += 1;
                    if attempt > MAX_RETRIES {
                        return Err(FetchFail::Error(format!(
                            "red inestable tras {MAX_RETRIES} reintentos: {e}"
                        )));
                    }
                    // Espera creciente (2, 4, ... hasta 15 s), atenta a pausa/cancelar.
                    let wait = Duration::from_secs((attempt as u64 * 2).min(15));
                    let steps = wait.as_millis() as u64 / 250;
                    for _ in 0..steps.max(1) {
                        if job.cancelled.load(Ordering::SeqCst) {
                            return Err(FetchFail::Cancelled);
                        }
                        if job.paused.load(Ordering::SeqCst) {
                            return Err(FetchFail::Paused);
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
                other => return other,
            }
        }
    }

    async fn fetch_once(client: &reqwest::Client, job: &Arc<JobInner>) -> Result<(), FetchFail> {
        use std::io::Write;
        if let Some(p) = job.dest.parent() {
            std::fs::create_dir_all(p).map_err(|e| FetchFail::Error(e.to_string()))?;
        }
        let mut pb = job.dest.clone().into_os_string();
        pb.push(".part");
        let part = PathBuf::from(pb);
        let have: u64 = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let mut req = client.get(&job.url);
        if have > 0 {
            req = req.header("Range", format!("bytes={have}-"));
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| FetchFail::Retry(format!("conexión: {e}")))?;
        if job.cancelled.load(Ordering::SeqCst) {
            return Err(FetchFail::Cancelled);
        }
        let code = resp.status().as_u16();
        if !resp.status().is_success() && code != 206 {
            // 4xx (salvo 408/429) es definitivo: token caducado, 404, etc.
            let retryable = code == 408 || code == 429 || code >= 500;
            return Err(if retryable {
                FetchFail::Retry(format!("HTTP {code}"))
            } else {
                FetchFail::Error(format!("HTTP {code}"))
            });
        }
        let resumed = code == 206 && have > 0;
        let clen = resp.content_length();
        let (mut done, total) = if resumed {
            (have, have + clen.unwrap_or(0))
        } else {
            (0u64, clen.unwrap_or(0))
        };
        *job.total.lock().unwrap() = total;
        *job.done.lock().unwrap() = done;
        let mut out = if resumed {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&part)
                .map_err(|e| FetchFail::Error(e.to_string()))?
        } else {
            std::fs::File::create(&part).map_err(|e| FetchFail::Error(e.to_string()))?
        };
        let mut got = 0u64;
        loop {
            if job.cancelled.load(Ordering::SeqCst) {
                return Err(FetchFail::Cancelled);
            }
            if job.paused.load(Ordering::SeqCst) {
                return Err(FetchFail::Paused);
            }
            match resp.chunk().await {
                Ok(None) => break,
                Ok(Some(bytes)) => {
                    out.write_all(&bytes)
                        .map_err(|e| FetchFail::Error(e.to_string()))?;
                    got += bytes.len() as u64;
                    done += bytes.len() as u64;
                    *job.done.lock().unwrap() = done;
                }
                Err(e) => {
                    return Err(FetchFail::Retry(format!(
                        "lectura tras {} MB: {e}",
                        done / 1_048_576
                    )))
                }
            }
        }
        // Cierre prematuro: si el servidor dijo cuánto manda y llegó menos,
        // se reanuda por Range en vez de dar el archivo por bueno.
        if let Some(cl) = clen {
            if got < cl {
                return Err(FetchFail::Retry(format!(
                    "descarga incompleta ({got}/{cl} bytes)"
                )));
            }
        }
        if job.cancelled.load(Ordering::SeqCst) {
            return Err(FetchFail::Cancelled);
        }
        if job.paused.load(Ordering::SeqCst) {
            return Err(FetchFail::Paused);
        }
        std::fs::rename(&part, &job.dest).map_err(|e| FetchFail::Error(e.to_string()))?;
        Ok(())
    }
}

enum FetchFail {
    Paused,
    Cancelled,
    Error(String),
    Retry(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un servidor local corta la primera respuesta a medias (con Content-Length
    /// mayor); el gestor debe reintentar por Range y completar el archivo.
    #[test]
    fn retry_resume_completes() {
        use std::io::{Read, Write};
        let data: Vec<u8> = (0..200_000usize).map(|i| (i % 251) as u8).collect();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_data = data.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { continue };
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let start = req
                    .lines()
                    .find(|l| l.to_lowercase().starts_with("range:"))
                    .and_then(|l| l.split("bytes=").nth(1))
                    .and_then(|v| v.split('-').next())
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let rest = srv_data.len() - start;
                let head = format!(
                    "HTTP/1.1 {} OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    if start > 0 { 206 } else { 200 },
                    rest
                );
                if s.write_all(head.as_bytes()).is_err() {
                    continue;
                }
                // Primera petición: cortar a los 50 KB para forzar el reintento.
                let end = if start == 0 {
                    (50_000).min(srv_data.len())
                } else {
                    srv_data.len()
                };
                let _ = s.write_all(&srv_data[start..end]);
                let _ = s.flush();
            }
        });
        let mgr = Arc::new(DownloadManager::new());
        let dest = std::env::temp_dir().join("qd_retry_test.bin");
        let _ = std::fs::remove_file(&dest);
        let _part = dest.with_file_name("qd_retry_test.bin.part");
        let _ = std::fs::remove_file(&_part);
        let id = mgr.add(
            &mgr,
            "test".into(),
            format!("http://{addr}/f"),
            dest.clone(),
        );
        let mut ok = false;
        for _ in 0..300 {
            if let Some(j) = mgr.snapshot().into_iter().find(|j| j.id == id) {
                match j.status {
                    JobStatus::Done => {
                        ok = true;
                        break;
                    }
                    JobStatus::Error | JobStatus::Cancelled => {
                        panic!("trabajo falló: {}", j.error)
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(ok, "no terminó a tiempo");
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        let _ = std::fs::remove_file(&dest);
    }
}
