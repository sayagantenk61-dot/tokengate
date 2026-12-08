# RUNBOOK tokengate

Panduan operasional harian: cara ngecek, cara ubah perilaku, dan cara
menyelamatkan kalau ada yang aneh. Penjelasan "kenapa" ada di
[ARCHITECTURE.md](ARCHITECTURE.md).

## Cheatsheet

```bash
tokengatectl status          # daemon hidup? counter sekarang berapa?
tokengatectl log 40          # tail log event (TRIGGER/PAUSE/RESET/...)
tokengatectl restart         # restart daemon (ambil binary terbaru)
tokengatectl stop            # matikan daemon

tokengate status             # counter tanpa cek daemon
tokengate reset              # reset counter manual (skrip sesi aktif)
tokengate probe --agent-pid <PID>   # debug: kandidat pause yang dilihat
tokengate selftest           # uji pause/resume di proses dummy
```

## Lokasi semua komponen

| Item | Path |
|---|---|
| Binary | `~/.cargo/bin/tokengate` |
| Launcher | `~/.local/bin/tokengatectl` |
| Log | `~/.hermes/logs/tokengate.log` |
| Log stderr daemon (panic) | `~/.hermes/logs/tokengate.log.err` |
| PID file | `~/.hermes/runtime/tokengate.pid` |
| DB counter | `~/.hermes/state.db` |
| Source | `~/tokengate` |

## Mengubah perilaku daemon

`tokengatectl start|restart` meneruskan argumen ekstra ke `tokengate watch`.
Env var juga didukung oleh launcher:

| Env var | Default | Fungsi |
|---|---|---|
| `TOKENGATE_THRESHOLD` | `150000` | ambang token |
| `TOKENGATE_BIN` | `~/.cargo/bin/tokengate` | binary yang dijalankan |
| `TOKENGATE_LOG` | `~/.hermes/logs/tokengate.log` | file log |
| `TOKENGATE_PIDFILE` | `~/.hermes/runtime/tokengate.pid` | pid file |

Contoh: threshold 100k + latch TTL 1 menit:

```bash
tokengatectl restart --threshold 100000 --arm-ttl-ms 60000
```

Opsi lengkap `tokengate watch` (lihat `--help` untuk versi terkini):

| Opsi | Default | Arti |
|---|---|---|
| `--threshold N` | 150000 | ambang spend |
| `--metric spend\|total` | spend | spend tanpa cache_read; total semua |
| `--interval-ms N` | 1000 | polling counter (fase IDLE) |
| `--arm-ttl-ms N` | 300000 | lama latch nyiaga |
| `--hold-ms N` | 2000 | durasi SIGSTOP sebelum SIGCONT |
| `--session ID` | autodetect | police session tertentu |
| `--agent-pid N` | autodetect | PID agent (dari lease runtime) |
| `--db PATH` | `~/.hermes/state.db` | path DB |
| `--log PATH` | — | file log (default stdout) |
| `--no-resume` | off | jangan SIGCONT (biarkan suspend manual) |
| `--dry-run` | off | log saja, tanpa pause/reset |
| `--once` | off | satu siklus lalu keluar |

## Membaca log

Satu event per baris, format `[epoch.mmm] LEVEL pesan`:

```
TRIGGER → RESET → (PAUSE+RESUME | ARMED → LATCH → PAUSE → RESET → RESUME | ARMED → DISARM)
```

- `PAUSE ... (Group(N), pid=M)` — terminal di-SIGSTOP; **N adalah group yang
  di-RESUME** di baris berikutnya.
- `RESET ... (usage rows=K, session row=1)` — K baris `session_model_usage`
  + 1 baris `sessions` di-nol-kan. Ledger biaya tidak tersentuh.
- `DISARM latch expired` — latch lepas tanpa nangkep terminal. Kalau ini
  muncul berulang tiap `--arm-ttl-ms`, berarti budget jebol terus tapi nggak
  ada command terminal yang jalan — cek apakah sesi masih dipakai, atau
  threshold terlalu rendah.

## Troubleshooting

### Daemon mati tapi counter masih jalan

```bash
tokengatectl status            # daemon: STOPPED?
tokengatectl start
```

Selama daemon mati **tidak ada yang dijeda** — counter bebas jebol. Daemon
mati TIDAK mem-bekukan terminal yang sedang jalan (pause selalu berpasangan
dengan resume dari proses yang sama yang masih hidup).

### Ada terminal nyangkut ter-suspend (kasus jarang)

Hanya mungkin terjadi kalau daemon dibunuh paksa **persis di antara** PAUSE
dan RESUME (jendela 2 detik), misal `kill -KILL` manual. Cara selamatkan:

```bash
grep PAUSE ~/.hermes/logs/tokengate.log | tail -3
# lihat scope-nya, misal: PAUSE terminal suspended (Group(17975), pid=17975)
kill -CONT -17975    # SIGCONT ke GROUP (minus di depan penting)
```

Verifikasi: `ps -eo pid,stat,cmd | grep ' T '` tidak lagi menampilkan proses
ber-status `T`.

### `tokengatectl start` gagal

```bash
cat ~/.hermes/logs/tokengate.log.err   # stderr daemon (panic / crash)
```

Penyebab umum: binary belum ada (`cargo build --release` + `install`), atau
pid file basi — `tokengatectl stop` otomatis bersihkan pid file.

### Counter tidak mau reset / nilai aneh

```bash
sqlite3 ~/.hermes/state.db \
  "SELECT session_id, input_tokens FROM session_model_usage WHERE session_id='20261208_045901_876f10';"
tokengate reset
tokengate status
```

`tokengate reset` nol-kan kolom token tapi **menyimpan** `api_call_count` dan
ledger biaya — kalau angka biaya hilang, itu bukan tokengate (cek Hermes).

### Pause tidak pernah terjadi padahal TRIGGER ramai

Tiga penyebab yang pernah nyata terjadi (semua sudah diperbaiki + di-pin test,
tapi bagus untuk diagnose ulang):

1. **Threshold kepentok saat nggak ada terminal** — normal; latch (ARMED)
   akan nangkep command berikutnya. Kalau DISARM terus berulang, tidak ada
   command yang jalan sama sekali.
2. **cwd sesi = folder project** dan ada filter nama project di cmdline —
   sudah DIHAPUS dari kode; kalau rebuild dari source lama, jangan
   reintroduce.
3. **Daemon pakai binary lama** — `cargo build --release` + `install` +
   `tokengatectl restart`, cek mtime binary (`ls -l ~/.cargo/bin/tokengate`)
   vs source.

### Debug apa yang dilihat pause logic

```bash
tokengate probe --agent-pid <PID>
```

Keluaran: agent PID, ancestor chain, dan daftar kandidat terminal dengan
alasan skip/sah. Kandidat sah harus group leader (`pgid==pid`).

## Jangan lakukan

- **Jangan reintroduce filter cmdline "tokengate"/nama project** — mematikan
  pause diam-diam saat cwd = folder project (bug historis).
- **Jangan lemaskan cek group leader (`pgid == pid`)** — tanpa itu, proses
  non-leader seperti `npm` membawa SIGSTOP ke group container (pgid 7 di panel
  ini) dan membekukan segalanya termasuk daemon itu sendiri.
- **Jangan `kill -KILL` daemon secara rutin** — pakai `tokengatectl stop`
  (SIGTERM, shutdown rapi). `kill -KILL` menyisakan jendela PAUSE-tanpa-RESUME
  2 detik.
- **Jangan jalankan dua daemon sekaligus** — pid file mencegahnya, tapi kalau
  pid file dihapus manual, dua daemon akan saling rebutan pause/resume.

## Kalibrasi angka (referensi panel ini)

Sesi kerja berat di panel ini menghabiskan ~130k–200k token per putaran
turn (context besar dikirim ulang tiap API call). Dengan default:

- Threshold 150000 → TRIGGER kira-kira sekali per 1–2 turn berat.
- Hold 2000 ms → jeda terasa tapi tidak mengganggu; work di terminal
  tidak hilang (proses di-resume, bukan dibunuh).
- Cache_read tidak dihitung (metric `spend`) karena cache hit murah —
  kalau mau budget kasar termasuk cache, pakai `--metric total`.
