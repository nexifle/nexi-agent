# Nexi Agent

CLI untuk coding yang ditulis dalam Rust. Versi awal ini menyediakan chat lokal dan composer. Pesan hanya tersimpan selama sesi berjalan. Belum ada integrasi LLM, akses proyek, atau eksekusi perintah.

## Menjalankan

Gunakan Rust stable dengan Cargo dan terminal Unix yang mendukung ANSI.

```sh
cargo run
```

Ketik pesan dan tekan Enter untuk menambahkannya ke riwayat. Gunakan panah kiri dan kanan untuk memindahkan kursor, Home dan End untuk berpindah ke awal dan akhir teks, serta Backspace dan Delete untuk menghapus karakter. Tekan Ctrl+C atau Ctrl+D untuk keluar.

## Struktur

- `src/main.rs` mengatur mode terminal, membaca input, dan mendeteksi perubahan ukuran layar melalui `rustix`.
- `src/chat.rs` menangani tombol, draft, dan riwayat pesan.
- `src/view.rs` menggambar chat dan composer langsung dengan ANSI. Pengukuran teks menggunakan `unicode-width` dan `unicode-segmentation`.

Jalankan `cargo test` untuk menguji input dan tampilan.
