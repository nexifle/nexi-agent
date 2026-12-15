# Nexi Agent

CLI coding berbasis Rust untuk terminal Unix yang mendukung ANSI. TUI digambar langsung tanpa pustaka TUI. Jalankan dengan Rust stable dan Cargo.

```sh
cargo run
```

Tanpa konfigurasi, chat berjalan lokal dan pesan hanya tampil selama sesi. Enter mengirim pesan. Ctrl+C atau Ctrl+D keluar.

## Konfigurasi LLM

Salin [contoh konfigurasi](config.example.toml) dan isi variabel lingkungan `OPENAI_API_KEY` di shell sebelum menjalankan Nexi.

```sh
mkdir -p ~/.local/nexi-agent
cp -n config.example.toml ~/.local/nexi-agent/config.toml
cargo run
```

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

## Pengembangan

- `src/main.rs`, `chat.rs`, dan `view.rs` mengatur terminal, composer, serta tampilan chat.
- `src/config.rs` membaca TOML dan memeriksa pilihan provider serta model.
- `src/session.rs` mengelola riwayat dan menjalankan permintaan di thread terpisah.
- `src/llm.rs` menangani HTTP, format pesan, dan konversi byte gambar melalui `Image::from_bytes`.

Jalankan `cargo test` untuk menguji TUI, konfigurasi, dan kedua protokol dengan server HTTP lokal tanpa API key.

## Navigasi chat

Scrollbar muncul di sisi kanan saat riwayat melebihi ruang chat. Composer tetap di bawah. Saat Anda membaca pesan lama, jawaban baru tidak menggeser posisi baca. Kirim pesan atau kembali ke bawah untuk mengikuti pesan terbaru.

| Kontrol | Fungsi |
| --- | --- |
| ↑ / ↓ | Gulir satu baris |
| Roda mouse | Gulir tiga baris pada terminal dengan dukungan mouse SGR |
| Page Up / Page Down | Gulir satu halaman dengan satu baris yang tetap terlihat |
| Ctrl+Home / Ctrl+End | Ke awal atau akhir riwayat |
| Home / End | Ke awal atau akhir teks di composer |

Untuk memilih teks dengan mouse, tahan Shift jika terminal mendukungnya.

## Mengukur renderer

Jalankan benchmark di mode release. Setiap skenario menggunakan 10.000 pesan sintetis pada terminal 120 × 40. Waktu mencakup pemrosesan input dan pembuatan ANSI di memori. Benchmark tidak menulis frame ke terminal dan tidak menghubungi LLM.

```sh
cargo build --release --example render
for scenario in typing long scroll resize; do
    /usr/bin/time -f 'CPU %U + %S s, RSS %M KiB' target/release/examples/render "$scenario"
done
```

`cold` mengukur frame pertama. `steady` menunjukkan rata-rata per frame setelah indeks terbentuk. Skenario `long` menambahkan pesan Unicode panjang, sedangkan `resize` bergantian antara 119 dan 120 kolom tanpa mengubah pembungkusan teks. Jika lebar baru mengubah pembungkusan, renderer menghitung ulang indeks baris.
