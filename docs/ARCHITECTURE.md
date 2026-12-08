# Arsitektur tokengate

Dokumen ini jelasin **bagaimana tokengate bekerja dari dalam** — state machine,
module map, semantik DB, dan guard keselamatan. Untuk operasional harian, lihat
[RUNBOOK.md](RUNBOOK.md).

## Gambaran besar

```
┌─────────────┐   read 1/s    ┌──────────────┐  delta SQL   ┌─────────────────┐
│ state.db    │◄──────────────│  tokengate   │─────────────►│ state.db        │
│ (counter)   │               │  daemon      │  reset -> 0  │ (counter)       │
└─────────────┘               └──────┬───────┘              └─────────────────┘
                                     │ /proc polling (40ms saat ARMED)
                                     ▼
                              ┌──────────────┐
                              │ terminal cmd │  SIGSTOP → hold 2s → SIGCONT
                              │ (group leader│  (process group, semua child ikut)
                              │  pgid==pid)  │
                              └──────────────┘
```

Satu binary Rust (`tokengate`) dengan sub-command `watch | status | reset |
probe | selftest`. Mode produksi: `tokengatectl` (wrapper bash) menjalankan
`watch` sebagai daemon detached (`setsid nohup` + pidfile — container ini nggak
punya systemd).

## State machine

```
                 ┌─────────────────────────────────────────────┐
                 │                    IDLE                     │
                 │  poll counter tiap --interval-ms (1s)       │
                 └──────────────┬──────────────────────────────┘
                                │ spend >= threshold
                                ▼
                 ┌─────────────────────────────────────────────┐
                 │                  TRIGGER                    │
                 │  RESET counter -> 0 (selalu)                │
                 └──────┬───────────────────────┬──────────────┘
                        │ terminal hidup        │ nggak ada terminal
                        ▼                       ▼
        ┌───────────────────────┐   ┌────────────────────────────┐
        │ PAUSE sekarang juga   │   │ ARMED (latch, TTL          │
        │ hold --hold-ms        │   │ --arm-ttl-ms, default 5m)  │
        │ RESUME -> IDLE        │   │ hot loop /proc tanpa DB    │
        └───────────────────────┘   └──────┬─────────────────────┘
                                           │ terminal baru spawn
                                           ▼
                            ┌────────────────────────────┐
                            │ LATCH: PAUSE terminal baru │
                            │ RESET counter -> 0 lagi    │
                            │ RESUME -> IDLE             │
                            └────────────────────────────┘
                                           │ TTL habis, nggak ada terminal
                                           ▼
                            ┌────────────────────────────┐
                            │ DISARM -> IDLE             │
                            │ (counter TIDAK direset;    │
                            │  poll berikutnya pasti     │
                            │  TRIGGER ulang, jadi siklus│
                            │  ARM→DISARM→TRIGGER→ARM    │
                            │  berulang tiap arm-ttl)    │
                            └────────────────────────────┘
```

Properti penting:

- **Satu siklus = satu pause.** Counter di-reset di TRIGGER (dan lagi saat
  LATCH pause), jadi tidak ada pause bertubi-tubi dalam satu jebolan budget.
- **ARMED itu hot loop tanpa DB.** Selama nyiaga, daemon cuma polling `/proc`
  tiap 40 ms — tidak menyentuh SQLite, jadi tidak bisa ke-block oleh write
  lock Hermes.
- **DISARM tidak mereset.** Konsekuensinya tercatat di diagram: kalau budget
  jebol tapi tidak ada terminal yang muncul selama arm-ttl, gate akan
  TRIGGER→ARM→DISARM berulang tiap periode TTL (2 baris log per periode).
  Ini perilaku asli, bukan bug.

## Module map

| File | Isi |
|---|---|
| `src/main.rs` | Entry + CLI parsing, `cmd_watch` (loop utama + state machine), `trip` (pause→reset→resume sekarang), `latch_wait` (hot loop ARMED), `latch_pause` (eksekusi pause hasil latch), `restore_sigpipe` |
| `src/db.rs` | `read_usage` (jumlahkan counter dari `session_model_usage` + selisih baris `sessions`), `reset_tokens` (nol-kan kolom token, pertahankan ledger), deteksi session aktif & `agent_pid` dari lease runtime |
| `src/proc.rs` | Baca `/proc`: `live_pids`, `ancestor_chain`, `find_running_terminal[_excluding]`, `PauseScope` (pilih target sinyal yang aman), `suspend`/`release`, `is_hermes_infra` |
| `src/tests.rs` | 20 unit test (semantik DB, parsing `/proc`, guard pause, latch) |
| `tests/test_production_topology.py` | Integrasi end-to-end di process tree beneran: pause→state T, resume→clean, counter reset, log lengkap |

## Semantik data (kenapa dijamin nggak salah hitung)

- Hermes nulis counter per API call pakai **delta SQL** (`col = col + ?`),
  bukan overwrite. Maka reset ke 0 itu "nempel": API call berikutnya langsung
  menambah dari 0 lagi.
- `read_usage` menjumlahkan **semua baris** `session_model_usage` untuk session
  target, lalu menambahkan **selisih** `sessions.input_tokens` terhadap jumlah
  itu. Baris `sessions` yang sudah ter-mirror persis di tabel model **tidak
  dihitung dua kali** (di-pin oleh unit test `read_usage_does_not_double_count…`
  dan `read_usage_adds_sessions_row_excess`).
- `reset_tokens` menolkan kolom token di kedua tabel tapi **menyimpan**
  `api_call_count` dan ledger biaya (`estimated_cost_usd`, `actual_cost_usd`)
  — budget rolling, historis biaya tetap utuh.

## Target pause: kenapa aturannya ketat

Pause dikirim ke **process group**, bukan pid tunggal — child dari shell
(command pipeline, subshell) ikut freeze bareng. Ini ampuh tapi berbahaya
kalau salah sasaran: pernah ketahuan saat pengujian bahwa `npm` di-wrap dalam
group leader **pgid=7** (group entrypoint container). `kill -STOP -7` akan
membekukan seluruh container termasuk daemon ini sendiri — dan daemon yang
beken tidak bisa men-RESUME apa pun.

Karena itu target pause **wajib** lolos semua filter ini:

1. **Group leader** — `pgid == pid`. Terminal command Hermes selalu group
   leader (spawn dengan `start_new_session=True`); `npm`/node/dashboard yang
   nempel group container (pgid ≠ pid) otomatis gugur.
2. **Bukan infra Hermes** — node TUI, kernel runner, dashboard, dan proses
   tokengate sendiri di-skip via `is_hermes_infra`.
3. **Bukan ancestor sendiri** — `ancestor_chain()` daemon selalu masuk exclude
   list.
4. **Cmdline terbaca** — proses yang `/proc/<pid>/cmdline`-nya gagal dibaca
   di-skip (default aman).

Catatan desain yang sengaja: **tidak ada** filter "cmdline mengandung nama
project". Hermes menempelkan `builtin cd -- <cwd>` ke setiap command wrapper,
jadi begitu cwd sesi = folder project, SEMUA command mengandung kata itu dan
pause mati diam-diam. Bug nyata ini pernah terjadi dan sekarang di-pin oleh
regresi test.

## Format log

`~/.hermes/logs/tokengate.log`, satu event per baris:

```
[<epoch.mmm>] <LEVEL>  <pesan>
```

| Level | Arti |
|---|---|
| `TRIGGER` | counter jebol; ditulis detail spend per komponen |
| `RESET` | counter di-nol-kan (jumlah baris yang disentuh dicantumkan) |
| `ARMED` | latch mulai nyiaga (durasi TTL dicantumkan) |
| `LATCH` | terminal baru terdeteksi oleh latch |
| `PAUSE` | SIGSTOP terkirim (scope + pid + cmdline) |
| `RESUME` | SIGCONT terkirim |
| `DISARM` | latch expired tanpa terminal |

Contoh siklus nyata dari produksi panel ini (2026-12-08):

```
[1796713245.525] TRIGGER spend=2081478 >= threshold=150000 (in=2080000 out=1039 cache_r=1081344 cache_w=0 reason=439 calls=321)
[1796713245.528] RESET  token counters -> 0 (usage rows=8, session row=1)
[1796713245.529] ARMED  gate armed for 300000ms — next terminal command will be suspended
[1796713249.846] LATCH  terminal command detected (Group(17975), pid=17975) :: /usr/bin/bash -c source /home/container/.hermes/cache/terminal/hermes-snap-601419b24254.sh >/dev/null 2>&1 || true
[1796713249.846] PAUSE  terminal suspended (Group(17975), pid=17975)
[1796713249.847] RESET  token counters -> 0 (usage rows=8, session rows=1)
[1796713251.848] RESUME terminal released (Group(17975), pid=17975)
```

Detail teknis kecil yang terlihat di contoh: cmdline wrapper di atas sengaja
dipilih "netral" (tidak mengandung nama project) — persis kasus yang dulu
membuat pause mati diam-diam.

## Keandalan CLI

- Rust secara default mengabaikan SIGPIPE; `tokengate status | head` akan
  panic "Broken pipe" di halfway print. `fn main()` memanggil
  `restore_sigpipe()` sebelum apa pun, jadi CLI exit silent + clean saat pipe
  ditutup (regresi diuji manual: `pipe-exit=0`).
- Sinyal: SIGTERM/SIGINT/SIGHUP memicu shutdown rapi; ARMED hot loop juga
  cek flag shutdown tiap tick, jadi `tokengatectl stop` responsif bahkan saat
  nyiaga.
