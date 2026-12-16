# Nexi Agent

CLI coding berbasis Rust untuk terminal Unix yang mendukung ANSI. TUI digambar langsung tanpa pustaka TUI. Jalankan dengan Rust stable dan Cargo.

```sh
cargo run
```

Tanpa konfigurasi, chat berjalan lokal dan pesan hanya tampil selama sesi. Enter mengirim pesan. Ctrl+D keluar. Ctrl+C mengosongkan draft atau keluar jika draft sudah kosong.

## Markdown di chat

Pesan pengguna dan balasan model mendukung judul, teks tebal, miring, coret, kutipan, daftar, kotak centang, tabel, tautan, serta kode inline dan blok kode. Composer menampilkan sumber Markdown dan model menerima teks aslinya. Nexi menampilkan alamat tautan di samping judulnya. Kode inline memakai teks tebal dengan latar karamel. Tabel mengikuti perataan kolom Markdown. Sel panjang membungkus teks dan tabel yang terlalu lebar beralih ke tampilan vertikal. Blok kode mempertahankan indentasi dan memakai latar berbeda.

Nexi memakai `pulldown-cmark` tanpa fitur bawaan untuk membaca Markdown. Hasilnya disimpan dan pesan bertabel ditata ulang saat lebar terminal berubah. Renderer ANSI Nexi mengatur gaya dan pemenggalan baris sesuai lebar terminal.

## Gambar dan folder sesi

Salin gambar atau tangkapan layar, lalu tekan **Ctrl+V** atau **Alt+V** di composer. Nexi mengambil gambar dari clipboard desktop dan menyimpannya sebagai PNG. Jika clipboard berisi teks, Nexi memasukkannya ke draft. Pintasan paste bawaan terminal seperti Ctrl+Shift+V biasanya hanya meneruskan teks. Akses clipboard memerlukan sesi desktop yang tersedia bagi proses Nexi, termasuk saat menggunakan tmux.

Setiap gambar muncul sebagai satu lampiran, misalnya `[#image 1]` dan `[#image 2]`. Nomornya mengikuti urutan paste dalam sesi. Anda bisa memindahkan kursor melewati lampiran, menghapusnya, serta memakai undo dan redo. Tekan Enter untuk mengirim gambar dengan atau tanpa teks. Model menerima gambar sesuai urutannya di draft. Menghapus lampiran dari draft membatalkan pengiriman gambar itu. File PNG tetap tersimpan di folder sesi.

Tekan **Ctrl+klik** pada label gambar bergaris bawah di composer atau riwayat untuk membuka PNG dengan aplikasi desktop. Label yang diketik sendiri tidak membuka file. Nexi menyediakan tautan OSC 8 dan juga menangani Ctrl+klik jika terminal meneruskan input mouse SGR. Beberapa terminal memakai pintasan sendiri untuk membuka tautan. Jika keduanya tidak tersedia, buka file langsung dari folder sesi.

Setiap kali CLI dijalankan, termasuk dalam mode lokal, Nexi membuat folder baru di `~/.nexi-agent/sessions/YYYY-MM-DD/<uuid>/` dengan tanggal lokal. Gambar disimpan sebagai `image-1.png`, `image-2.png`, dan seterusnya. Nexi juga memeriksa sesi lama setiap kali dijalankan. Hanya folder UUID kosong dengan tanggal minimal tujuh hari kalender yang lalu yang dihapus. Folder yang berisi file tetap disimpan. Riwayat percakapan belum ditulis ke JSONL.

## Konfigurasi LLM

Salin [contoh konfigurasi](config.example.toml) dan isi variabel lingkungan `OPENAI_API_KEY` di shell sebelum menjalankan Nexi.

```sh
mkdir -p ~/.config/nexi-agent
cp -n config.example.toml ~/.config/nexi-agent/config.toml
cargo run
```

Konfigurasi dibaca dari `$XDG_CONFIG_HOME/nexi-agent/config.toml`, dan dari `~/.config/nexi-agent/config.toml` bila variabel itu tidak diset atau tidak absolut. Berkas lama di `~/.local/nexi-agent/config.toml` dipindahkan otomatis satu kali ke lokasi baru; bila pemindahan tidak memungkinkan (direktori hanya-baca atau beda filesystem), Nexi tetap membaca berkas lama di tempatnya tanpa mengubah isinya.

Folder sesi dan gambar tidak ikut berpindah: keduanya tetap di `~/.nexi-agent/sessions/`.

Contoh memakai Responses API secara default. Untuk memilih Chat Completions atau model lain saat memulai sesi, gunakan nama provider dan ID model yang terdaftar.

```sh
cargo run -- --model openai-chat/gpt-4.1
cargo run -- --model openai/gpt-4.1-mini --image layar.png --image diagram.jpg
```

Setiap `--image` melampirkan satu gambar lokal ke pesan pertama. Pilih model yang menerima gambar. Format yang didukung meliputi PNG, JPEG, WebP, dan GIF nonanimasi. Nexi mengenali format berdasarkan header file. Provider memvalidasi isi gambar.

Nexi mengirim ulang riwayat sesi, termasuk gambar, pada setiap permintaan ke provider yang dipilih. Ini dapat menambah biaya token. Jawaban muncul setelah permintaan selesai. Saat menunggu, Anda bisa mengetik pesan berikutnya. Jika permintaan pertama gagal, gambar tetap terlampir untuk percobaan berikutnya.

## Menambah provider

Tambahkan blok berikut ke TOML untuk server lokal yang kompatibel, lalu sesuaikan URL dan ID model.

```toml
[providers.local]
api = "chat-completions"
base_url = "http://127.0.0.1:8080/v1"
models = ["model-a", "model-b"]
```

Gunakan `--model local/model-a` atau ubah `default_model` di bagian atas TOML. Nilai `api` menentukan endpoint yang ditambahkan ke `base_url`, yaitu `chat-completions` untuk `/chat/completions` atau `responses` untuk `/responses`. Bila perlu autentikasi Bearer, isi `api_key_env` dengan nama variabel lingkungan yang menyimpan kunci. Gunakan HTTPS untuk server jarak jauh.

## Wizard `/provider`

Ketik `/provider` di composer untuk membuka wizard. Pilih `Add provider` untuk mengisi protokol, nama, base URL, lalu autentikasi dan model. Pilih `Manage provider` untuk membuka daftar provider, mengubah pengaturan, menguji koneksi, menduplikasi, atau menghapusnya; `Delete provider` membuka konfirmasi dengan pilihan awal `Cancel`. Konfigurasi baru ditulis ke TOML hanya saat Anda memilih `Save provider`, dan langsung berlaku tanpa memulai ulang CLI. Semua label di dalam wizard berbahasa Inggris.

### Model dan metadata

Baris `Models` pada detail provider membuka submenu yang memuat lima aksi lalu daftar model terdaftar:

| Aksi | Perilaku |
| --- | --- |
| `View models` | Daftar model hanya-baca; baris menampilkan nama tampilan (atau ID), konteks terformat (`1M`, `200K`, `2,048`) bila diketahui, dan `IMG` bila `input_modalities` memuat `image`. Kolom yang tidak diketahui dilewati, bukan diganti tanda `-`. Model aktif membawa penanda terpilih. Footer berisi jumlah model. |
| `Fetch available models` | Mengambil `GET {base_url}/models` di latar belakang, lalu multi-select dengan pencarian. Model yang sudah terdaftar ditandai `Added` dan tidak bisa dipilih lagi. Footer berbunyi `{dipilih} selected · {baru} new · {terdaftar} existing`. `enter` menambahkan ID baru beserta metadata dari respons. Halaman gagal menyediakan `Retry`, `Edit API key`, `Edit base URL`, `Add manually`, dan `Back`. |
| `Add model manually` | ID dipisah koma atau spasi. Masukan kosong, ID duplikat, dan ID yang sudah terdaftar ditolak dengan pesan status; tidak ada yang ditulis saat ditolak. |
| `Remove models` | Multi-select model terdaftar, lalu konfirmasi `Delete model(s)?` dengan pilihan awal `Cancel`. Setelah dihapus, `default_model` diperbaiki dengan aturan yang sama seperti penghapusan provider. |
| `Refresh metadata` | Multi-select model terdaftar yang respons servernya kini membawa metadata. `enter` mengisi **hanya** kolom yang masih kosong: `context_window`, `max_input_tokens`, `max_output_tokens`, `input_modalities`, `output_modalities`, dan `pricing`. Nilai yang sudah Anda isi tidak pernah ditimpa, dan status berbunyi `Updated N models` atau `No metadata changes`. |

Pembacaan `/models` menerima bentuk OpenAI `{"data":[{"id": …}]}` dan kolom tambahan OpenRouter: `context_length`, `top_provider.context_length`, `max_context_length`, `pricing.prompt`/`pricing.completion` (USD per token, dikalikan 1e6 untuk harga per satu juta token), `architecture.input_modalities`/`output_modalities`, serta `supported_parameters` (`tools` menjadi `capabilities.tool_calling`, `reasoning` menjadi `thinking.support = "auto"`). Kolom yang tidak ada dibiarkan kosong, dan entri yang tidak terbaca dilewati tanpa menggagalkan pengambilan daftar.

### Perubahan konfigurasi langsung berlaku

Setiap penyimpanan dari wizard diterapkan ke sesi yang sedang berjalan. Status model, effort, dan `context_window` di footer diperbarui seketika tanpa menunggu balasan, sedangkan klien HTTP dibangun ulang di thread pekerja sehingga riwayat percakapan tetap utuh. Model yang tidak aktif (`enabled = false`) dan konfigurasi yang gagal validasi ditolak dengan pesan, bukan gagal diam-diam. Bila klien baru tidak bisa dibangun, kesalahannya muncul sebagai pesan error di chat sementara klien lama tetap dipakai, sehingga percobaan kirim dapat diulang. Mengaktifkan model lain melalui `Set as default`, penghapusan model, atau penyimpanan yang mengubah `default_model` berlaku pada permintaan berikutnya.

## Pengembangan

- `src/main.rs`, `chat.rs`, dan `view.rs` mengatur terminal, composer, serta tampilan chat.
- `src/config.rs` membaca TOML dan memeriksa pilihan provider serta model.
- `src/session.rs` mengelola riwayat dan menjalankan permintaan di thread terpisah.
- `src/llm.rs` menangani HTTP, format pesan, dan konversi byte gambar melalui `Image::from_bytes`.

Jalankan `cargo test` untuk menguji TUI, konfigurasi, dan kedua protokol dengan server HTTP lokal tanpa API key.

## How to verify

The release checks and the manual QA walkthrough live in two versioned procedures, so you do not need any agent tooling to find or run them. They are plain `SKILL.md` documents that a human can follow step by step (no pi required).

- `.agents/skills/nexi-agent-preflight/SKILL.md` — the gate sequence: `cargo fmt -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`, then a release build.
- `.agents/skills/nexi-agent-wizard-qa/SKILL.md` — interactive QA: a scratch `HOME`, a mock OpenAI-compatible server, a tmux pane walk through the wizard, and assertions on the written config.
- `AGENTS.md` — the cross-terminal rules (Kitty/xterm key protocols, tmux, resize handling, terminal restore) that every change must keep working.

## Composer

Tekan **Enter** untuk mengirim seluruh draft. Gunakan **Shift+Enter** atau **Ctrl+J** untuk membuat baris baru. Jika terminal mengirim kode yang sama untuk Shift+Enter dan Enter, gunakan Ctrl+J. Nexi mengenali protokol keyboard Kitty dan xterm modifyOtherKeys.

Paste beberapa baris sekaligus untuk memasukkannya ke composer. Tekan **Enter** setelah selesai mengedit untuk mengirim. Nexi memakai *bracketed paste*. Pada terminal tanpa dukungan ini, Nexi mengenali teks yang masuk beruntun. Jika terminal mengirim pemisah baris secara terpisah dengan jeda panjang, pemisah itu bisa terbaca sebagai Enter.

Paste lebih dari 30 baris atau 4.000 karakter tampil sebagai satu lampiran teks, misalnya `[#255 lines]`. Gunakan ← dan → untuk melewatinya, **Backspace** dari kanan atau **Delete** dari kiri untuk menghapusnya sekaligus. Anda bisa menyisipkan teks dan baris baru di kedua sisinya. Riwayat chat menampilkan label ringkas. Model menerima isi lampiran di posisi label saat pesan dikirim.

Gunakan **Ctrl+←** untuk menuju awal kata dan **Ctrl+→** untuk menuju akhir kata. Navigasi ini bisa melewati pergantian baris dan memperlakukan setiap lampiran sebagai satu kata. Jika terminal menangkap pintasan tersebut, coba **Alt+← / →** atau **Alt+B / Alt+F**.

Tekan **Ctrl+Backspace** atau **Alt+Backspace** untuk menghapus sampai awal kata sebelumnya. **Ctrl+W** juga bisa digunakan jika terminal mengirim kode yang sama untuk Ctrl+Backspace dan Backspace biasa. **Ctrl+Delete** atau **Alt+Delete** menghapus sampai akhir kata berikutnya. Setiap lampiran dihitung sebagai satu kata.

Gunakan **Ctrl+Z** untuk membatalkan perubahan dan **Ctrl+Y** untuk mengulanginya. **Ctrl+Shift+Z** juga bisa digunakan untuk redo jika terminal membedakannya dari Ctrl+Z. Ketikan berurutan dikelompokkan per kata. Paste dan penghapusan seluruh draft dengan **Ctrl+C** masing-masing bisa dibatalkan dalam satu langkah, termasuk lampiran dan posisi kursor. Riwayat undo dihapus saat draft dikirim.

Tekan **Ctrl+K** untuk menghapus seluruh baris tempat kursor berada, termasuk lampiran di baris itu. Teks yang terbungkus otomatis tetap dianggap satu baris sampai ada pemisah baris.

Saat draft lebih dari satu baris, ↑ dan ↓ memindahkan kursor antarbaris, termasuk baris yang terbungkus otomatis. Gulir dengan roda mouse di atas teks composer atau seret scrollbar di sisi kanannya untuk melihat bagian lain tanpa memindahkan kursor. Saat Anda mengetik lagi, composer kembali menampilkan kursor.

Klik teks untuk memindahkan kursor. Indikator `↑ 2 baris` dan `↓ 3 baris` menunjukkan jumlah baris yang tersembunyi di atas dan di bawah composer, termasuk baris yang terbungkus otomatis.

| Tinggi terminal | Maksimum baris teks composer |
| --- | --- |
| 3–5 | 1 |
| 6–11 | 2 |
| 12–19 | 3 |
| 20 ke atas | 40% dari tinggi terminal, dibulatkan ke bawah |

Composer tumbuh mengikuti isi draft. Pada terminal setinggi 24, 43, dan 60 baris, batasnya masing-masing 9, 17, dan 24 baris teks.

## Menyalin pesan

Klik **⧉** di kanan atas pesan pengguna atau balasan model. Ikon berubah selama sekitar 1,5 detik menjadi **✓** jika berhasil atau **×** jika gagal. **Ctrl+G** menyalin pesan paling bawah yang terlihat. Pintasan ini juga tersedia saat lebar terminal kurang dari 16 kolom dan ikon disembunyikan.

Nexi menyalin Markdown asli dan isi lengkap lampiran teks. Gambar tetap berupa label seperti `[#image 1]`. Fitur ini memerlukan akses ke clipboard desktop tempat Nexi berjalan.

## Navigasi chat

Scrollbar muncul di sisi kanan saat riwayat melebihi ruang chat. Composer tetap di bawah. Saat Anda membaca pesan lama, jawaban baru tidak menggeser posisi baca. Kirim pesan atau kembali ke bawah untuk mengikuti pesan terbaru.

| Kontrol | Fungsi |
| --- | --- |
| ↑ / ↓ | Gulir satu baris chat saat draft kosong atau satu baris |
| Roda mouse | Gulir tiga baris pada terminal dengan dukungan mouse SGR |
| Klik atau seret scrollbar | Lompat ke posisi yang dipilih atau geser dengan tombol kiri mouse |
| Home / End | Ke awal atau akhir baris aktif, termasuk bagian yang terbungkus otomatis |
| Ctrl+Home / Ctrl+End | Ke awal atau akhir draft. Saat draft kosong, ke awal atau akhir riwayat chat |
| Ctrl+A / Ctrl+E | Ke awal atau akhir draft |
| Page Up / Page Down | Pindah satu halaman di composer jika ada baris tersembunyi. Jika seluruh draft terlihat, gulir riwayat chat |
| Ctrl+Page Up / Ctrl+Page Down | Gulir satu halaman riwayat chat meski composer bisa digulir |

Untuk memilih teks dengan mouse, tahan Shift jika terminal mendukungnya.

## Status sesi

Di bawah composer, Nexi menampilkan model, thinking effort, direktori kerja dan penggunaan token dari permintaan terakhir yang berhasil. `local` berarti belum ada koneksi LLM. Nilai `default` berarti provider menentukan effort dan belum melaporkan nilainya.

| Indikator | Arti |
| --- | --- |
| `ctx` | Estimasi porsi konteks dari total token dibagi kapasitas model. Persentase tampil jika kapasitas model diketahui. |
| `in` / `out` | Token masukan dan keluaran |
| `total` | Total token untuk satu permintaan, termasuk riwayat yang dikirim ulang |
| `cache` | Persentase token masukan yang berasal dari cache provider |

Nexi hanya menampilkan statistik yang tersedia, termasuk nilai nol. Statistik sejajar dengan model dan thinking effort, lalu turun ke baris berikutnya saat ruang tidak cukup. Footer disembunyikan jika terminal lebih kecil dari 28 kolom atau 8 baris.

Tambahkan pengaturan di bawah ini untuk model yang terdaftar di provider. Ganti `ID-MODEL` dan kapasitas sesuai endpoint. Isi `reasoning_effort` hanya jika model mendukungnya. Nilai tersebut ikut dikirim ke API.

```toml
[providers.openai.settings."ID-MODEL"]
context_window = 128000
reasoning_effort = "medium"
```

## Pengaturan model

Setiap model bisa membawa metadata dan pengaturan permintaan sendiri di tabel `providers.<provider>.settings."<id model>"`. Semua kunci opsional; model tanpa tabel settings memakai pengaturan provider. Nexi hanya menulis pengaturan yang Anda isi, jadi TOML lama tetap terbaca dan tetap ditulis dengan bentuk yang sama. Salinan lengkap ada di [contoh konfigurasi](config.example.toml).

| Kunci | Arti |
| --- | --- |
| `display_name` | Label di daftar model. Tanpa nilai, ID model yang dipakai. |
| `description` | Catatan pendek tentang model. Tidak dikirim ke API. |
| `enabled` | `false` menyembunyikan model. Tanpa nilai berarti aktif. |
| `api` | `responses` atau `chat-completions` untuk model ini saja. Tanpa nilai mengikuti provider. |
| `context_window` | Total kapasitas konteks. Dipakai footer `ctx`. |
| `max_input_tokens`, `max_output_tokens` | Batas masukan dan keluaran. Tidak boleh melebihi `context_window`. |
| `default_output_tokens` | Batas keluaran yang dikirim setiap permintaan. Tanpa nilai berarti `auto`. Tidak boleh melebihi `max_output_tokens`. |
| `reasoning_effort` | Nilai effort lama, misalnya `medium`. Tetap didukung. |
| `input_modalities`, `output_modalities` | `text`, `image`, `audio`, `video`, `file`. Tanpa nilai berarti tidak ditentukan. |
| `thinking` | Cara model menerima pengaturan reasoning. Lihat di bawah. |
| `capabilities` | `tool_calling`, `parallel_tool_calls`, `streaming`, `structured_output`, `system_message`, `prompt_caching`. Masing-masing `auto`, `enabled`, atau `disabled`. |
| `pricing` | `input_per_million`, `output_per_million`, `cache_read_per_million`, `cache_write_per_million` dalam USD per satu juta token. Harus bilangan terbatas dan tidak negatif. |
| `advanced` | `temperature` (0.0–2.0), `top_p` (0.0–1.0), `max_retries`, `request_timeout_secs` (bawaan 120 detik), `headers`, `extra_params`, dan `compatibility`. |

`advanced.headers` digabungkan di atas header provider, dan nilai dari sisi model menang. `advanced.extra_params` digabungkan ke badan permintaan JSON dan menimpa nilai bawaan Nexi, kecuali `messages`, `model`, dan `stream` yang tidak pernah bisa ditimpa. Batas keluaran dikirim sebagai `max_tokens` pada Chat Completions dan `max_output_tokens` pada Responses. `compatibility.max_tokens_field = "enabled"` meminta `max_tokens`; Chat Completions memang sudah memakainya, sedangkan Responses tidak punya kolom itu sehingga tetap memakai `max_output_tokens`.

Model reasoning bisa menjelaskan bentuk payload yang diterima provider:

```toml
[providers.openai.settings."ID-MODEL".thinking]
support = "enabled"
default_effort = "medium"
efforts = ["minimal", "low", "medium", "high"]
format = "thinking-budget"
budget = 4096

[providers.openai.settings."ID-MODEL".thinking.mapping]
low = "low"
medium = 4096
high = "omit"
xhigh = "unsupported"
```

`format` berisi `auto` (bentuk bawaan tiap protokol), `reasoning-effort` (kolom `reasoning_effort` di akar badan), `reasoning-effort-nested` (`reasoning.effort`), `thinking-budget` (`thinking.budget_tokens`), atau `custom:jalur.bertitik` untuk kolom lain. `budget` berisi `auto` atau jumlah token. Nilai `mapping` boleh berupa teks apa pun, bilangan bulat, `true`/`false`, `omit` (tidak ada payload thinking untuk effort itu), atau `unsupported`. Tanpa blok `thinking`, perilakunya sama seperti sebelumnya: `reasoning.effort` untuk Responses dan `reasoning_effort` di akar untuk Chat Completions.

Sebelum konfigurasi dipakai, Nexi memeriksa kunci provider (slug huruf kecil), `base_url`, pasangan `api_key`/`api_key_env`, nama variabel lingkungan, ID model yang kosong atau ganda, kunci `settings` yang tidak terdaftar di `models`, batas token yang saling bertentangan, effort yang tidak ada di `efforts`, rentang `temperature`/`top_p`, nilai `pricing`, dan `default_model` yang harus menunjuk provider/model yang terdaftar. Konfigurasi yang gagal pemeriksaan tidak pernah ditulis ke disk.

## Mengukur renderer

Jalankan benchmark di mode release. Setiap skenario menggunakan 10.000 pesan sintetis pada terminal 120 × 40. Waktu mencakup pemrosesan input dan pembuatan ANSI di memori. Benchmark tidak menulis frame ke terminal dan tidak menghubungi LLM.

```sh
cargo build --release --example render
for scenario in typing long scroll resize; do
    /usr/bin/time -f 'CPU %U + %S s, RSS %M KiB' target/release/examples/render "$scenario"
done
```

`cold` mengukur frame pertama. `steady` menunjukkan rata-rata per frame setelah indeks terbentuk. Skenario `long` menambahkan pesan Unicode panjang, sedangkan `resize` bergantian antara 119 dan 120 kolom tanpa mengubah pembungkusan teks. Jika lebar baru mengubah pembungkusan, renderer menghitung ulang indeks baris.
