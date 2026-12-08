# tokengate — Token Budget Guardrail untuk Hermes Agent

Rust daemon yang **njaga pengeluaran token** Hermes Agent. Kalau counter token
nyentuh **150.000**, dia otomatis:

1. **MENJEDA terminal** yang lagi jalan (SIGSTOP ke process group-nya)
2. **RESET counter token ke 0** (di `state.db`)
3. **RESUME terminal** (SIGCONT) —Proses nggak dibunuh, work lanjut

Kalau threshold kepentok saat **nggak ada terminal jalan** (kasus mayoritas —
token numpuk di fase LLM thinking), gate **nyiaga (ARMED)** dan men-SIGSTOP
terminal command berikutnya begitu spawn (LATCH).

Loop-nya ngulang terus, jadi tiap 150k token ada checkpoint otomatis.

**Docs lengkap:**

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — state machine, module map, guard keselamatan, format log
- [docs/RUNBOOK.md](docs/RUNBOOK.md) — operasional harian, troubleshooting, kalibrasi angka
- [docs/CHANGELOG.md](docs/CHANGELOG.md) — riwayat versi & bug yang pernah ketemu
- [docs/postmortem.html](docs/postmortem.html) — post-mortem interaktif: 11 langkah cara
  membangun + 5 kasus bug nyata dengan bukti log mentah ([versi online](https://sayagantenk61-dot.github.io/tokengate/postmortem.html))

## Kenapa perlu

Counter token Hermes di `~/.hermes/state.db` cuma nambah, nggak pernah reset.
Without guard, session bisa runaway ke ratusan ribu token sebelum kompresi
context jalan. `tokengate` bikin budget token jadi **rolling window**.

## Cara kerja

| Komponen | Detail |
|---|---|
| Sumber counter | `sessions` + `session_model_usage` di `~/.hermes/state.db` (live, write per API call via delta SQL) |
| Metrik default | `spend` = input + output + reasoning + cache_write (cache_read tidak dihitung — itu cache hit, murah) |
| Target pause | Terminal command milik agent: process **group leader** di bawah agent PID (`pgid == pid`), di-SIGSTOP |
| Reset | `UPDATE ... SET input_tokens=0, output_tokens=0, ...` untuk session aktif + semua baris `session_model_usage` |
| Resume | SIGCONT ke scope yang sama, setelah `--hold-ms` (default 2000ms) |

Counter ditulis Hermes dengan **delta SQL** (`col = col + ?`), jadi reset itu
nempel: counter langsung naik lagi dari 0 pada API call berikutnya.

### Kenapa perlu latch (ARMED)

Token numpuk di fase LLM thinking, bukan saat terminal jalan. Akibatnya
threshold sering kepentok justru saat **nggak ada terminal hidup** — kalau cuma
"pause yang ada sekarang", gate-nya nggak pernah benar-benar ngejeda apa pun.

Jadi alurnya dua fase:

1. **TRIGGER** — counter ≥ ambang → reset ke 0 → kalau ada terminal jalan,
   langsung di-pause sekarang juga.
2. **ARMED** — kalau nggak ada yang jalan, gate nyiaga sampai
   `--arm-ttl-ms`. Terminal command **berikutnya** yang muncul langsung
   di-SIGSTOP begitu spawn (polling 40 ms, tanpa baca DB), lalu SIGCONT
   setelah `--hold-ms`.

Satu siklus = satu pause. Setelah itu latch balik nyiaga di threshold
berikutnya, jadi polanya berulang: jebol → jeda → reset → jebol → jeda → reset.

### Guard keselamatan

- **Hanya group leader** (`pgid == pid`) yang jadi target. Ini yang bikin
  `npm`/node/dashboard Hermes (pgid = pgid container) nggak pernah di-SIGSTOP —
  dulu sempat kejadian `kill -STOP -7` yang bisa membekukan seluruh container.
- **Ancestor chain** proses sentinel + dirinya sendiri selalu di-exclude.
- Command yang lahir dari direktori project **tetap** jadi target: Hermes
  menempelkan `builtin cd -- <cwd>` ke setiap wrapper, jadi pencocokan nama
  project di cmdline sengaja TIDAK dipakai (itu bug yang bikin pause mati
  diam-diam saat cwd = folder project).

## Install

Binary sudah terpasang di `~/.cargo/bin/tokengate` (PATH sudah diarahkan).

```bash
# build ulang dari source
cd ~/tokengate && cargo build --release
install -m 0755 target/release/tokengate ~/.cargo/bin/tokengate

# launcher (start/stop/restart/status/log)
install -m 0755 scripts/tokengatectl ~/.local/bin/tokengatectl
```

## Pakai

```bash
tokengate watch --threshold 150000     # jalanin watcher (foreground)
tokengate status                      # cek counter sekarang
tokengate reset                       # reset counter manual
tokengate probe --agent-pid 47        # debug: apa yang dilihat pause logic
tokengate selftest                    # self-test pause/resume

tokengatectl start                     # daemon detached (dipakai produksi)
tokengatectl stop
tokengatectl restart
tokengatectl status
```

## Opsi

```
--threshold N     ambang token (default 150000)
--metric spend|total   spend = tanpa cache_read (default); total = semua
--interval-ms N   polling interval counter (default 1000)
--arm-ttl-ms N    berapa lama latch nyiaga nunggu terminal berikutnya (default 300000)
--hold-ms N       lama terminal dijeda sebelum resume (default 2000)
--once            satu cycle lalu keluar
--no-resume       terminal dibiarkan ter-suspend (manual resume)
--dry-run         report saja, nggak pause/reset
--session ID      police session tertentu
--agent-pid N     PID agent (default: autodetect dari lease runtime)
--db PATH         path ke state.db
--log PATH        file log
```

## Verifikasi

```bash
cd ~/tokengate
hermes verify --json                # full: build+test via .hermes/environment.json (CLI — tanpa boot/readiness)
hermes verify --json --skip-start   # targeted scope, hasil sama
cargo test --release                # 20 unit tests (DB semantics, proc detection, latch, pause guards)
cargo clippy --release --all-targets   # 0 issues
python3 tests/test_production_topology.py   # 5/5 integration (real process tree)
```

Unit test memperketat semantik penting:

- `read_usage` **tidak** menghitung dua kali baris `sessions` yang sudah
  ter-mirror di `session_model_usage`, tapi **menambahkan** selisihnya saat
  jalur gateway menulis absolute.
- `reset_tokens` me-nol-kan semua kolom token di kedua tabel, tapi **tetap
  menyimpan** `api_call_count` dan ledger biaya (`estimated_cost_usd`,
  `actual_cost_usd`).
- `parse_stat` benar untuk `comm` yang mengandung spasi + kurung.
- Hermes infra (node TUI, kernel runner, daemon ini sendiri) **tidak pernah**
  jadi target pause; cmdline yang tidak terbaca juga di-skip (default aman).

## Status di panel ini

| Item | Nilai |
|---|---|
| Binary | `~/.cargo/bin/tokengate` |
| Launcher | `~/.local/bin/tokengatectl` |
| Log | `~/.hermes/logs/tokengate.log` |
| PID file | `~/.hermes/runtime/tokengate.pid` |
| Source | `~/tokengate` (Cargo project) |

## Catatan

- Pause = SIGSTOP ke **process group**, jadi semua child ikut freeze.
- Hermes infra (node TUI, kernel runner) **tidak pernah** di-pause.
- Kalau daemon mati, terminal yang ter-suspend **tetap suspend** — parse
  `PAUSE terminal suspended (Group(N), pid=M)` dari log, lalu
  `kill -CONT -N` (SIGCONT ke group; detail lengkap di RUNBOOK).
- Container ini nggak punya systemd, jadi daemon dijalankan via `setsid nohup`.
