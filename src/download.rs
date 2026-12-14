#![forbid(unsafe_code)]
use crate::config::{self, Engine};
use reqwest::{Client, header};
use ring::digest::{Context, SHA256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};

struct Asset {
    repo: &'static str,
    dir: &'static str,
    name: &'static str,
    size: u64,
    hash: &'static str,
}

const VAD: Asset = Asset {
    repo: "ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b",
    dir: config::VAD_DIR,
    name: config::VAD_FILE,
    size: 885098,
    hash: "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
};
const WHISPER: Asset = Asset {
    repo: "ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1",
    dir: config::ASR_DIR,
    name: config::ASR_FILE,
    size: 1624555275,
    hash: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
};
const fn qwen(
    repo: &'static str,
    dir: &'static str,
    config_size: u64,
    config_hash: &'static str,
    size: u64,
    hash: &'static str,
) -> [Asset; 3] {
    [
        Asset {
            repo,
            dir,
            name: "config.json",
            size: config_size,
            hash: config_hash,
        },
        Asset {
            repo,
            dir,
            name: "tokenizer.json",
            size: 11429653,
            hash: "fe1fad59be22a41ee293363fcf95fdedbc7c93f3b49270b1d2e18bd1399a7a05",
        },
        Asset {
            repo,
            dir,
            name: "model.safetensors",
            size,
            hash,
        },
    ]
}
const SMALL: [Asset; 3] = qwen(
    "Qwen/Qwen3-ASR-0.6B-hf/resolve/7f1569a48a89f3e3f4dc3a5c9d28bddd903bc76c",
    config::QWEN_DIR,
    2398,
    "9eecf6f1b383e343889c2e6010e632590fa57d4bc678e151c7d6a160a0dfb04a",
    1564928088,
    "d3f212dd20abecd315d830bc54ae3865e56ebfc3276484e57b771288ba27fd35",
);
const LARGE: [Asset; 3] = qwen(
    "Qwen/Qwen3-ASR-1.7B-hf/resolve/bcd2b5b7f32b480ab5790554cfa8347f246a14f3",
    config::QWEN17_DIR,
    2399,
    "117ac8e63e2af7cae3665e5a632d6eb03f5f384915519ceb6403c15ec6533f63",
    4076193080,
    "2db53c7d81bd9b8cbc6a074e89be2c968a0d373fb4ee68bb1b1e14f7042dfee1",
);

#[derive(Clone, Copy, Default)]
pub struct Plan {
    pub engine: Engine,
    pub asr: bool,
    pub vad: bool,
}
impl Plan {
    fn files(self) -> impl Iterator<Item = &'static Asset> {
        let files: &[Asset] = match self.engine {
            _ if !self.asr => &[],
            Engine::Whisper => &[WHISPER],
            Engine::Qwen3Asr => &SMALL,
            Engine::Qwen3Asr17 => &LARGE,
            _ => &[],
        };
        files.iter().chain(self.vad.then_some(&VAD))
    }
    pub fn total(self) -> u64 {
        self.files().map(|f| f.size).sum()
    }
    pub fn saved(self) -> u64 {
        let Some(root) = config::app_dir() else { return 0 };
        self.files()
            .map(|f| {
                let path = root.join("models").join(f.dir).join(f.name);
                partial(&path).metadata().map_or(0, |m| m.len().min(f.size))
            })
            .sum()
    }
}

fn partial(path: &Path) -> PathBuf {
    path.with_added_extension("part")
}

#[derive(Clone, Copy, Default)]
pub enum Stage {
    #[default]
    Connecting,
    Receiving,
    Checking,
    Waiting(u64),
    Paused,
    Failed(&'static str, &'static str),
    Ready,
}
#[derive(Clone, Copy, Default)]
pub struct Progress {
    pub bytes: u64,
    pub stage: Stage,
}
pub struct Job {
    pub plan: Plan,
    pub progress: watch::Receiver<Progress>,
    pub stop: Option<oneshot::Sender<()>>,
}
const DISK: Stage = Stage::Failed("Periksa ruang dan izin folder.", "Check disk space and permissions.");
const NETWORK: Stage = Stage::Failed("Periksa koneksi internet.", "Check your internet connection.");
const INVALID: Stage = Stage::Failed("File rusak. Unduh ulang.", "Invalid file. Download again.");
impl Plan {
    pub fn discard(self) -> Result<(), Job> {
        if let Some(root) = config::app_dir() {
            for f in self.files() {
                if let Err(e) = fs::remove_file(partial(&root.join("models").join(f.dir).join(f.name)))
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    let (_, progress) = watch::channel(Progress {
                        bytes: self.saved(),
                        stage: DISK,
                    });
                    return Err(Job {
                        plan: self,
                        progress,
                        stop: None,
                    });
                }
            }
        }
        Ok(())
    }
    pub fn start(self, ctx: eframe::egui::Context) -> Job {
        let (tx, progress) = watch::channel(Progress {
            bytes: self.saved(),
            stage: Stage::Connecting,
        });
        let (stop, mut cancel) = oneshot::channel();
        let failed = tx.clone();
        if std::thread::Builder::new()
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| NETWORK)
                    .and_then(|rt| {
                        rt.block_on(async {
                            tokio::select! {
                                _=&mut cancel=>Err(Stage::Paused),
                                result=self.run(&tx)=>result
                            }
                        })
                    });
                tx.send_modify(|p| p.stage = result.err().unwrap_or(Stage::Ready));
                ctx.request_repaint();
            })
            .is_err()
        {
            failed.send_modify(|p| p.stage = Stage::Failed("Gagal memulai unduhan.", "Cannot start download."));
        }
        Job {
            plan: self,
            progress,
            stop: Some(stop),
        }
    }
    async fn run(self, tx: &watch::Sender<Progress>) -> Result<(), Stage> {
        let root = config::app_dir().ok_or(DISK)?.join("models");
        let client = Client::builder()
            .https_only(true)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| NETWORK)?;
        let mut base = 0;
        for file in self.files() {
            let dir = root.join(file.dir);
            fs::create_dir_all(&dir).map_err(|_| DISK)?;
            let url = format!("https://huggingface.co/{}/{}", file.repo, file.name);
            file.fetch(&client, &url, &dir.join(file.name), base, tx).await?;
            base += file.size;
        }
        Ok(())
    }
}

impl Asset {
    async fn verify(&self, path: &Path) -> Result<bool, Stage> {
        let mut file = fs::File::open(path).map_err(|_| DISK)?;
        let mut digest = Context::new(&SHA256);
        let mut buf = vec![0; 1024 * 1024];
        loop {
            let n = file.read(&mut buf).map_err(|_| DISK)?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
            tokio::task::yield_now().await;
        }
        let hash: String = digest.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
        Ok(hash == self.hash)
    }

    async fn fetch(
        &self,
        client: &Client,
        url: &str,
        path: &Path,
        base: u64,
        tx: &watch::Sender<Progress>,
    ) -> Result<(), Stage> {
        let report = |bytes, stage| {
            tx.send_replace(Progress {
                bytes: base + bytes,
                stage,
            })
        };
        if path.try_exists().map_err(|_| DISK)? {
            tx.send_modify(|p| p.stage = Stage::Checking);
            return if self.verify(path).await? {
                Ok(())
            } else {
                Err(Stage::Failed(
                    "File berbeda. Pilih lokasi lain.",
                    "File differs. Choose another path.",
                ))
            };
        }
        let part = partial(path);
        let mut offset = match part.metadata() {
            Ok(m) => m.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(_) => return Err(DISK),
        };
        if offset > self.size {
            fs::remove_file(&part).map_err(|_| DISK)?;
            offset = 0;
        }
        let mut retries = 0;
        while offset < self.size {
            report(offset, Stage::Connecting);
            let before = offset;
            let mut req = client.get(url);
            if offset > 0 {
                req = req.header(header::RANGE, format!("bytes={offset}-"));
            }
            if let Ok(mut response) = req.send().await {
                let status = response.status().as_u16();
                match status {
                    200 | 206 => {
                        if status == 206 {
                            let expected = format!("bytes {offset}-{}/{}", self.size - 1, self.size);
                            if response
                                .headers()
                                .get(header::CONTENT_RANGE)
                                .is_none_or(|h| h != expected.as_str())
                            {
                                return Err(Stage::Failed(
                                    "Rentang unduhan tidak sesuai.",
                                    "Invalid download range.",
                                ));
                            }
                        } else {
                            offset = 0;
                        }
                        if response.content_length().is_some_and(|len| len != self.size - offset) {
                            return Err(INVALID);
                        }
                        let mut output = fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .truncate(offset == 0)
                            .append(offset > 0)
                            .open(&part)
                            .map_err(|_| DISK)?;
                        while let Ok(Some(bytes)) = response.chunk().await {
                            if bytes.len() as u64 > self.size - offset {
                                return Err(INVALID);
                            }
                            output.write_all(&bytes).map_err(|_| DISK)?;
                            offset += bytes.len() as u64;
                            report(offset, Stage::Receiving);
                        }
                        output.sync_data().map_err(|_| DISK)?;
                    }
                    403 if retries < 3 => {}
                    408 | 429 | 500..=599 => {}
                    _ => return Err(Stage::Failed("Model tidak tersedia.", "Model unavailable.")),
                }
            }
            if offset == self.size {
                break;
            }
            if offset > before {
                retries = 0;
            }
            let secs = [2, 4, 8, 16, 30, 60][retries.min(5)];
            retries += 1;
            let jitter = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_millis();
            let until = Instant::now() + Duration::from_secs(secs) + Duration::from_millis(jitter as u64);
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                report(offset, Stage::Waiting(left.as_secs() + 1));
                tokio::time::sleep(left.min(Duration::from_secs(1))).await;
            }
        }
        report(offset, Stage::Checking);
        if offset != self.size || !self.verify(&part).await? {
            fs::remove_file(&part).map_err(|_| DISK)?;
            report(0, INVALID);
            return Err(INVALID);
        }
        fs::rename(part, path).map_err(|_| DISK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    #[tokio::test]
    async fn interrupted_download_resumes_and_checks_responses() -> std::io::Result<()> {
        let asset = Asset {
            size: 3,
            hash: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ..WHISPER
        };
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(std::io::Error::other)?;
        let path = std::env::temp_dir().join(format!("fi-download-{}", std::process::id()));
        let part = partial(&path);
        let (tx, _rx) = watch::channel(Progress::default());
        let full = "200 OK\r\nContent-Length: 3\r\n\r\nabc";
        let partial = "206 Partial Content\r\nContent-Range: bytes 1-2/3\r\nContent-Length: 2\r\n\r\nbc";
        for (index, replies) in [
            vec!["200 OK\r\nContent-Length: 3\r\n\r\na", partial],
            vec![partial],
            vec![full],
            vec!["206 Partial Content\r\nContent-Range: bytes 0-1/3\r\nContent-Length: 2\r\n\r\nbc"],
            vec!["200 OK\r\nContent-Length: 3\r\n\r\nbad"],
        ]
        .into_iter()
        .enumerate()
        {
            if index > 0 {
                fs::write(&part, b"a")?;
            }
            let server = TcpListener::bind("127.0.0.1:0")?;
            let url = format!("http://{}/file", server.local_addr()?);
            let worker = std::thread::spawn(move || -> std::io::Result<()> {
                for (attempt, reply) in replies.into_iter().enumerate() {
                    let (mut tcp, _) = server.accept()?;
                    let lines = BufReader::new(&tcp)
                        .lines()
                        .map_while(Result::ok)
                        .take_while(|s| !s.is_empty());
                    let range = lines.into_iter().any(|s| s.eq_ignore_ascii_case("range: bytes=1-"));
                    assert_eq!(range, index > 0 || attempt > 0);
                    write!(tcp, "HTTP/1.1 {reply}")?;
                }
                Ok(())
            });
            let result = tokio::time::timeout(Duration::from_secs(9), asset.fetch(&client, &url, &path, 0, &tx))
                .await
                .map_err(std::io::Error::other)?;
            worker.join().map_err(|_| std::io::Error::other("HTTP"))??;
            assert_eq!(result.is_ok(), index < 3);
            if index < 3 {
                assert_eq!(fs::read(&path)?, b"abc");
                fs::remove_file(&path)?;
            } else {
                assert!(!path.exists());
                if index == 3 {
                    assert_eq!(fs::read(&part)?, b"a");
                } else {
                    assert!(!part.exists());
                }
            }
        }
        Ok(())
    }
}
