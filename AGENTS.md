# AGENTS.md — `untypo`

**untypo**, Linux ve macOS ortamları için tek binary olarak derlenen, mevcut GNU Bash (`4.4+`) oturumunu bozmadan saran, yazarken canlı soluk öneri ve orta dizin dahil typo-tolerant tamamlama sağlayan hafif bir PTY shell wrapper'dır.

## Modül Haritası

- `src/cli.rs` — CLI argümanları (`--version`, `--help`, `uninstall`, `-l`/`--login`, `-c` passthrough) ve giriş.
- `src/uninstall.rs` — `# >>> untypo initialize >>>` / eski v0.1 auto-launch hook temizleyici, binary kaldırma ve `untypo uninstall` (`--dry-run`, `--keep-rc`).
- `src/protocol/mod.rs` — Oturuma özel nonce'lu `OSC 7337` stream ayrıştırıcı (`cwd`, `part`/`names`/`path` raporları, `prompt_start`, `ps1_start`, `prompt_ready`, `cmd_start`, `ps2`, `unsupported_bash`) ve alternate-screen dedektörü (platform bağımsız).
- `src/parser/` — Tırnak/escape/pipe/`sudo`/redirection tokenizer, `cd a && cat b` sanal `cwd` takibi ve komut rol/tehlike tablosu.
- `src/engine/` — Ağırlıklı Damerau-Levenshtein (QWERTY + TR-ASCII, rakam farkı yasak), mid-path beam search (`K = 3`), `$PATH`+builtin+alias+fonksiyon indeksi (Bash'in `compgen` raporuyla güncellenir), `HISTCONTROL=ignorespace` uyumlu geçmiş, sıralayıcı.
- `src/editor/` — `unicode-width` tabanlı UTF-8 güvenli satır tamponu ve minimal ANSI hayalet öneri çizicisi.
- `src/fs_cache.rs` — Arka plan thread'li, zaman aşımlı (`30 ms` / `150 ms`) ve max `5.000` girdili non-blocking dizin cache'i.
- `src/pty/` — `#[cfg(unix)]` altında Linux & macOS `openpty`, dinamik Bash `4.4+` çözümleyici (`UNTYPO_BASH` / `PATH` / Homebrew), Linux `memfd_create` + macOS kendini silen `0600` geçici `--rcfile` hook, `termios` ham mod ve sinyal yönetimi.
- `install.sh` & `scripts/test_install_sh.sh` — Linux/macOS için tek komutlu `SHA256SUMS.txt` doğrulamalı POSIX kurulum/kaldırma betiği (`--init`, `--uninstall`) ve çevrimdışı test paketi.
- `demos/` — README GIF'lerinin VHS kaynakları; `sh demos/record.sh` hepsini yeniden kaydeder.
- `docs/` — Kurulum ayrıntıları ve çalışma mantığı; README kısa kalır, ayrıntı buraya yazılır.

## Değişmez Mühendislik ve Güvenlik Kuralları

1. **Linter ve Panic Politikası (`Cargo.toml`):**
   - `clippy::all = "deny"`, `clippy::pedantic = "warn"`, `unwrap_used = "deny"`, `panic = "deny"`, `indexing_slicing = "deny"`, `string_slice = "deny"`.
   - Release profili `panic = "unwind"` kullanır; editor/engine çağrıları `catch_unwind` ile sarılarak herhangi bir iç hata anında oturumu öldürmek yerine kalıcı `DEGRADED_PASSTHROUGH` moduna geçer.
2. **Protokol ve OSC Injection Koruması:**
   - Her oturum başında CSPRNG'den 64-bit rastgele hex nonce üretilir; yalnızca `\e]7337;untypo;<nonce>;<event>\x07` (veya ST `\e\\`) işaretçileri kabul edilir (`prompt_start`, `cwd;<percent_encoded>`, `ps1_start`, `prompt_ready`, `cmd_start` via `PS0`, `ps2` via `PS2` başlangıcı, `unsupported_bash`).
   - `Enter` ile Bash'e teslim bracketed paste (`\e[200~...\e[201~\r`) ile yapılır; `SUBMITTING` durumunda bash echo'su `cmd_start`, `ps2`, `prompt_start`, `prompt_ready` veya 150 ms zaman aşımına kadar yutulur.
3. **Bash'e Devir, Type-Ahead ve Recursion Koruması:**
   - Öneri yokken `Tab` veya yönetilmeyen bir tuş (`Ctrl+R`, `Esc` vb.) geldiğinde satır ve imleç konumu (`\e[D` deltasıyla) Bash Readline'a aktarılıp sonraki `prompt_ready`'ye kadar `PASSTHROUGH` kalınır (`Yield to Bash`).
   - Komut çalışırken gelen type-ahead veya beklenmedik child çıktısı tespit edildiğinde o prompt'ta `PASSTHROUGH` kalınır.
   - `UNTYPO_PTY=<slave_pty>` ile yalnızca aynı PTY içindeki özyineleme engellenir; yeni `tmux` pane'leri sorunsuz çalışır. `SIGHUP`, `SIGTERM` ve `SIGWINCH` child süreç grubuna iletilir.
4. **Yanlış Düzeltme ve Veri Güvenliği:**
   - `Enter` asla kabul edilmemiş typo düzeltmesini otomatik uygulamaz.
   - İmleçten önceki bir kelimenin düzeltmesi (`EarlierFix`) ekranda gösterilmeden `Tab` ile uygulanmaz; aktif kelimenin önerisi her zaman önceliklidir.
   - Rakam farkları (`dspace7` ≠ `dspace9`), uzak yollar (`ssh`/`scp`/`rsync` remote/`docker exec`), kabuk genişletmeleri (`$VAR`, `*.log`, `{a,b}`) ve URL'ler düzeltilmez.
   - `Incomplete` (`EACCES`, `5.000` sınırı veya zaman aşımı) dizinlerde typo önerisi bastırılır.
   - `HISTCONTROL=ignorespace` uyulur; öneriler ekrana yazılmadan ANSI dizilerinden temizlenir ve satıra eklenirken güvenli tek tırnakla (`'...'`) kaçışlanır.

## Geliştirme, Lint ve Test Komutları

```bash
# Yerel / Docker içinde tam kalite kapısı
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# Docker (untypo-dev) ile Windows üzerinden Linux PTY testleri ve static musl build
docker build -f Dockerfile.dev -t untypo-dev .
docker run --rm -v "${PWD}:/workspace" untypo-dev bash -c "cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test"
docker run --rm -v "${PWD}:/workspace" untypo-dev bash -c "cargo build --release --target x86_64-unknown-linux-musl"
```
