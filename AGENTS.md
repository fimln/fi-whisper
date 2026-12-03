# fi-whisper

Aplikasi dikte Windows (Rust + egui 0.37) dengan mesin lokal Whisper/Qwen3-ASR (Silero VAD + GPU) dan cloud Google Chirp 3 (streaming PCM) / DeepSeek ASR (unggah WAV). Shortcut global merekam suara; hasil final diketik lewat SendInput. Repo publik: `fimln/fi-whisper` (MIT).

## Prinsip
- Mesin lokal tanpa jaringan. Koneksi cloud hanya saat sesi dikte cloud. Tanpa telemetry, preflight startup, izin tambahan, atau fallback otomatis.
- Jangan simpan audio, transkrip, judul jendela, isi clipboard, token, atau key ke disk/log. Semuanya hanya di RAM.
- `tokio`/`tonic`/`reqwest` hanya untuk worker cloud; komponen lokal memakai thread/channel standar. Jangan tambah dependensi, framework, ONNX, Python, downloader model, atau overlay tanpa diminta.
- Jangan mengetik ke jendela yang berubah, ke fi-whisper sendiri, atau mengirim Enter otomatis. Jika ragu, simpan untuk Salin manual.
- CPU fallback wajib terlihat di UI, tidak boleh mengaku GPU.

## Struktur
- `src/main.rs`: UI (header, Dikte, Hasil terakhir, Pengaturan, Model).
- `src/controller.rs`: state rekaman di thread sendiri (hotkey tetap jalan saat tersembunyi), sesi, penyisipan teks.
- `src/transcribe.rs`: worker model lokal (VAD, Whisper, Qwen3-ASR), abort per sesi, uji fixture `#[ignore]`.
- `src/cloud.rs`: ADC `authorized_user`, unggah WAV DeepSeek, streaming gRPC Chirp 3 (`us`/`eu`), cancel, batas bulanan UTC.
- `src/audio.rs`: CPAL + rtrb + rubato ke 16 kHz mono, batas 120 dtk; cloud memakai resampling inkremental dan buffer terbatas tanpa buang audio diam-diam.
- `src/focus/`: generator white/pink/brown noise (`5mdt_noise/noise` MIT, `assets/LICENSE-5mdt.txt`, Paul Kellet untuk pink) + SMTC Windows di HWND utama.
- `src/windows.rs`: single instance, hotkey, tray, foreground, SendInput Unicode, clipboard tanpa History.
- `src/config.rs`: `Engine`, `Language`, `GoogleConfig`, `DeepSeekConfig`, JSON atomik di `%LOCALAPPDATA%\fi-whisper\config.json` (abaikan `google.enabled`).
- `src/theme.rs`: palet, font, logo, ikon, helper UI.
- `vendor/qwen3-asr`: salinan `qwen3-asr` 0.2.2 dengan patch (`*-hf`, abort). Ubah seperlunya, catat di `docs/CREDITS.md`.
- `xtask/`: otomasi Rust (`setup-cuda`, `build`/`clippy`/`test`, `package`, `test-model`, `make-logo`) terpisah dari binary utama.
- `assets/`: logo (`cargo xtask make-logo`), ikon Octicons, screenshot README.

## Model & Cloud
- Model di `models\<folder>\` (tidak di-commit): `whisper-large-v3-turbo\ggml-large-v3-turbo.bin`, `silero-vad-v6.2.0\ggml-silero-v6.2.0.bin`, `Qwen3-ASR-0.6B-hf\`, `Qwen3-ASR-1.7B-hf\`. Model baru wajib pin revision dan verifikasi hash (`docs/MODEL-TEST.md`).
- Serde `"qwen3-asr"` = 0.6B (jangan diubah). `"google-chirp-3"` dan `"deepseek-asr"` tidak memuat model ASR/VAD lokal saat startup.
- DeepSeek: `DEEPSEEK_API_KEY` atau `deepseek.api_key`. Google ADC: `GOOGLE_APPLICATION_CREDENTIALS` atau lokasi standar gcloud (`authorized_user` saja). Jangan log key, token, atau detail respons server.
- `cloud-usage.json`: penghitung lokal durasi per bulan UTC per project Google dan `deepseek:api` (default 600 menit; cadangkan 120 dtk sebelum sesi lalu sesuaikan ke durasi PCM yang dikirim/disiapkan dibulatkan ke detik; reservasi tetap dihitung jika crash).
- Streaming Google memakai jadwal durasi audio tetap. Buffer penuh, gagal koneksi, atau batal menghentikan sesi tanpa menyisipkan hasil parsial/gagal. Hasil final melewati pemeriksaan sesi dan jendela tujuan yang sama dengan mesin lokal.

## UI & fi-focus
- Centang `Cegah layar mati` di bawah `Aktifkan fi-focus` menyimpan `keep_screen_on` (default mati) dan bekerja terpisah dari fi-focus. `SetThreadExecutionState` menjaga layar dan sistem tetap menyala saat idle, termasuk di tray. Permintaan berakhir saat centang dilepas atau aplikasi keluar. Sleep manual tetap tersedia.
- `Aktifkan fi-focus` menyimpan `focus_enabled` (default mati). Jika aktif, startup menyiapkan sesi media berhenti; memilih noise langsung memutar; Putar lanjutkan pilihan terakhir; Berikutnya/Sebelumnya siklik. Worker memakai WASAPI shared output sendiri; dikte tetap memakai mikrofon terpilih.
- Palet amber di `theme.rs`; teks di atas amber selalu `ON_ACCENT` (gelap). Tanpa dot status, hint mesin, atau tagline. Teks singkat ID/EN.
- Header Chirp 3 idle: badge `Chirp 3` + status `Siap` biasa. Kartu Model langsung menampilkan pengaturan project + `Setup ADC`, tanpa logo Google Cloud atau teks cek ADC.
- Hindari elemen muncul/hilang di baris tombol. Di `right_to_left`, tambah anak dengan urutan terbalik. `Id::new` dan `WidgetType` deprecated di egui 0.37.
- Cek visual MCP egui: `--features inspection` + `EGUI_INSPECTION=1` (jangan masuk build rilis).

## Perintah
```powershell
cargo xtask setup-cuda                                   # CUDA ke .local/ (sekali)
cargo xtask build --locked --release                     # fitur cuda,qwen-cuda
cargo xtask clippy --locked --all-targets -- -D warnings
cargo xtask test --locked --release
cargo xtask test --locked --release recording_completes_while_noise_is_playing -- --ignored
cargo xtask test --locked --release -- --ignored fixture --nocapture --test-threads=1
$env:FI_WHISPER_TEST_PROJECT = 'PROJECT_ID'              # opt-in tes cloud berbayar (serial)
cargo xtask test --locked --release cloud::tests::cloud_ -- --ignored --nocapture --test-threads=1
cargo xtask package                                      # dist/fi-whisper, tutup app dulu
cargo xtask make-logo
cargo xtask test-model --self-test
```
Peringatan `vswhere.exe` dan LNK4098 (LIBCMT) memang sudah ada dan tidak perlu diperbaiki.

## Verifikasi, Privasi & Workflow
- Setelah ubah kode: `cargo fmt`, clippy, unit test. Tambah uji fixture jika menyentuh worker/model; uji rekam+noise bersamaan & kontrol media saat tersembunyi untuk fi-focus; uji cloud opt-in (fixture, hening, batal, kuota, 120 dtk) untuk transport/audio cloud.
- Setelah perubahan kode aplikasi diverifikasi untuk build rilis non-test, perbarui `dist/fi-whisper` lewat `cargo xtask package` (tutup app dulu, tanpa `inspection`).
- Klaim GPU wajib disertai bukti log backend (`GPU CUDA0`) atau `nvidia-smi`. Laporkan apa yang diamati langsung dan yang belum diuji.
- Jangan commit `models/`, `dist/`, `target/`, `.local/`, `docs/model-test/`, WAV fixture, log, token, key, path pribadi, nama komputer, atau transkrip pengguna (fixture uji hanya FLEURS publik).
- Commit dan push hanya jika diminta (pesan singkat, bahasa Inggris).
- Jangan menulis komentar apapun di dalam kode (baik `//`, `///`, `//!`, maupun `/* ... */`).
- Balas dalam bahasa Indonesia, langsung ke inti, tanpa trope AI.
