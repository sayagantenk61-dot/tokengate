# Changelog tokengate

Semua tanggal adalah 2026-12-08 (panel ini, UTC). Format mengikuti
[Keep a Changelog](https://keepachangelog.com/) kasual.

## [Unreleased] — launcher: log duplikat & wrapper masuk repo

Audit kebersihan lokal menemukan launcher menulis setiap baris log **dua kali**.

### Fixed

- `tokengatectl start` me-redirect `stdout+stderr` ke `tokengate.log.out`
  sementara daemon sudah menulis baris yang sama ke `--log tokengate.log`.
  Hasilnya dua file identik yang tumbuh tanpa rotasi. Sekarang `stdout`
  dibuang (`/dev/null`) dan hanya `stderr` yang disimpan, di
  `tokengate.log.err` — file kecil yang isinya cuma panic/crash.

### Added

- `scripts/tokengatectl` — launcher akhirnya ikut terversioning. Sebelumnya
  hanya ada di `~/.local/bin/` sehingga perbaikan apa pun di situ tidak
  pernah sampai ke repo.

## [0.2.0] — 2026-12-08 — latch + hardening pause

Versi ini lahir dari audit "script dah jalan stabil?" — audit menemukan bahwa
versi 0.1.0 **kelihatannya** jalan (TRIGGER ramai, test hijau) tapi salah satu
fungsi intinya nyaris tidak pernah dieksekusi, plus satu bug yang nyaris
membekukan seluruh container.

### Added

- **Latch ARMED (ARM→LATCH)** — saat threshold kepentok tapi tidak ada
  terminal yang jalan (kasus mayoritas: token numpuk di fase LLM thinking),
  gate kini **nyiaga** sampai `--arm-ttl-ms` (default 5 menit) dan men-SIGSTOP
  terminal command **berikutnya** begitu spawn. Polling latch 40 ms dan
  **tidak menyentuh DB** di jalur ini, jadi tidak bisa ke-block write lock
  SQLite.
- **DISARM** — latch lepas sendiri saat TTL habis tanpa terminal; siklus
  ARM→DISARM→TRIGGER→ARM berulang tiap periode (perilaku terdokumentasi di
  ARCHITECTURE.md).
- Opsi CLI `--arm-ttl-ms N` (default 300000).
- Latch reset counter sekali lagi saat pause latch dieksekusi (satu siklus =
  satu pause, counter bersih per siklus).
- Unit test latch: snapshot-before-spawn, skip pid lama, group-leader guard,
  regresi infra (4 test baru; total 15 → 20).

### Fixed — kritis

- **Container-freeze via `npm` (pgid 7).** Sebelumnya target pause cukup
  "descendant dari agent"; `npm` yang di-wrap Hermes ternyata berada di group
  leader **pgid=7** = group entrypoint seluruh container. `SIGSTOP pgid 7`
  membekukan SEMUA proses termasuk daemon dan agent — dan daemon yang beken
  tidak bisa men-RESUME apa pun. Terdeteksi live saat pengujian dengan
  instance `--threshold 0` yang menampakkan `PAUSE (pgid=7, pid=npm)`.
  Sekarang: target **wajib group leader** (`pgid == pid`) + `PauseScope`
  eksplisit; semua signal lewat satu gate. Di-pin test
  `pause_scope_never_groups_a_foreign_pgid` dan
  `a_child_sharing_our_group_is_never_a_candidate`.
- **Pause mati diam-diam saat cwd = folder project.** Hermes menempelkan
  `builtin cd -- <cwd>` ke tiap command wrapper; filter lama
  `cmdline.contains("tokengate")` membuang SEMUA command foreground begitu
  sesi bekerja di `~/tokengate`. Inilah kenapa versi 0.1.0 mencatat
  **TRIGGER 8× tapi PAUSE hanya 1×**. Filter nama project dihapus; identitas
  "proses sendiri" kini via pid eksak + ancestor chain. Terbukti live:
  foreground command dari cwd project kini ter-LATCH dan di-pause.

### Fixed

- TRIGGER/PAUSE ratio 8:1 → sekarang setiap jebolan budget menghasilkan
  tepat satu pause (langsung atau via latch).
- Fase ARMED dulu mengecek kandidat lewat jalur yang bisa ke-block DB — kini
  hot loop `/proc` murni tanpa SQLite.

### Operational notes (bukan kode, tapi nyaris jadi insiden)

- **Binary stale setelah build:** `cargo test --release` tidak memperbarui
  `target/release/tokengate`; install ulang (`install -m 0755`) TANPA rebuild
  menyalin artifact lama. Siklus yang benar: `cargo build --release` →
  `install` → `tokengatectl restart`, lalu cek mtime binary vs source.
- Instance test liar (`--threshold 0`) meninggalkan proses orphan yang ikut
  jadi sasaran pause daemon produksi — selalu kill instance test dan cek
  `ps -eo pid,ppid,stat,cmd | grep 'tokengate watch'` sebelum uji live.

## [0.1.0] — 2026-12-08 — rilis awal

### Added

- Daemon `tokengate watch`: monitor counter session di
  `~/.hermes/state.db` (`sessions` + `session_model_usage`), threshold
  default **150000** token (metric `spend`), pause terminal command agent
  (SIGSTOP process group) → reset counter ke 0 → resume (SIGCONT) setelah
  `--hold-ms` 2000, berulang.
- Sub-command: `status`, `reset`, `probe`, `selftest`.
- `tokengatectl` (bash, `setsid nohup` + pidfile — container tanpa systemd):
  `start|stop|restart|status|log`, env `TOKENGATE_THRESHOLD/BIN/LOG/PIDFILE`.
- Deteksi session aktif & agent PID otomatis dari lease runtime Hermes.
- `--metric spend|total` (spend tanpa cache_read — cache hit murah),
  `--session`, `--agent-pid`, `--db`, `--log`, `--no-resume`, `--dry-run`,
  `--once`.
- Semantik DB aman: `read_usage` tidak menghitung ganda baris `sessions`
  yang ter-mirror, tapi menambahkan selisihnya saat gateway menulis absolute;
  `reset_tokens` menolkan token saja — `api_call_count` dan ledger biaya
  (`estimated_cost_usd`, `actual_cost_usd`) tetap utuh.
- 15 unit test + integrasi `tests/test_production_topology.py` (5 kasus di
  process tree nyata) + `hermes verify` hijau.

### Fixed

- **Panic "Broken pipe"** pada `tokengate status | head` — Rust mengabaikan
  SIGPIPE; `fn main()` kini memanggil `restore_sigpipe()` lebih dulu sehingga
  CLI exit silent saat pipe ditutup (regresi: `pipe-exit=0`).
- Clippy 0 warning: `repeat` → `repeat_n`, sort pakai `Reverse(starttime)`
  (proses terbaru = command in-flight), penanganan exit code selftest.

### Known limitations (disengaja, terdokumentasi)

- Command yang hidup < 40 ms bisa lolos latch (satu interval polling);
  pause untuk command serupa tidak berguna, jadi ini diterima.
- Pause adalah speed bump (`--hold-ms`), bukan stop permanen — sesuai tujuan
  alat: checkpoint budget rolling, bukan kill switch.
