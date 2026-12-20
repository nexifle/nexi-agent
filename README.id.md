# Nexi Agent

[English](README.md) | Bahasa Indonesia

Nexi Agent adalah asisten pemrograman berbasis Rust yang berjalan di terminal. Anda dapat memintanya menjelaskan kode, menyunting berkas, atau menjalankan pengujian di proyek Anda. Selama percakapan berlangsung, Anda bisa meninjau perubahan kode di Git dan memantau perintah yang dijalankan Nexi.

## Instalasi

Siapkan Rust 1.99.1 atau versi yang lebih baru, Cargo, dan terminal Unix yang mendukung ANSI. Jalankan perintah berikut dari direktori utama repositori ini:

```sh
cargo install --path . --locked
```

## Memulai sesi

Jalankan `nexi` di direktori proyek Anda. Sebelum Anda mengatur penyedia model, Nexi menyimpan pesan secara lokal tanpa mengirimkannya ke model.

1. Ketik `/provider` dan pilih **Add provider**. Masukkan detail koneksi, tambahkan model, lalu pilih **Save provider**.
2. Ketik `/models` untuk memilih model.
3. Ketik pertanyaan, lalu tekan **Enter**. Contoh: *Bagian kode mana yang membaca argumen baris perintah di proyek ini?*

Ketik `@` untuk merujuk ke berkas atau tekan **Ctrl+X** untuk membuka panel ruang kerja. Tekan **Ctrl+D** untuk keluar. Untuk melanjutkan sesi terakhir, jalankan `nexi --resume` di direktori yang sama.

## Dokumentasi

[Panduan pengguna (bahasa Inggris)](docs/guide.md) · [Contoh konfigurasi](config.example.toml) · [Konfigurasi server MCP](mcp.example.toml)

## Lisensi

[MIT](LICENSE)
