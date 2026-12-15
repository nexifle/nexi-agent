# Panduan pengembangan Nexi Agent

## Kompatibilitas lintas terminal

Setiap implementasi wajib mendukung berbagai jenis terminal. Pertahankan fungsi utama CLI dan TUI di terminal dengan kemampuan berbeda, termasuk saat dijalankan melalui tmux.

- Gunakan perilaku terminal standar sebagai dasar. Sediakan alternatif yang tetap berfungsi jika terminal tidak mendukung fitur tambahan seperti protokol keyboard Kitty, xterm modifyOtherKeys, mouse SGR, atau truecolor.
- Jangan mengandalkan satu urutan byte untuk satu tombol. Pertahankan Ctrl+C untuk mengosongkan draft atau keluar saat draft kosong, Ctrl+D untuk keluar, Enter untuk mengirim, dan Ctrl+J untuk membuat baris baru ketika terminal tidak membedakan Shift+Enter dari Enter.
- Pastikan navigasi tetap bisa dilakukan dengan keyboard tanpa mouse. Jaga keterbacaan saat ukuran terminal berubah dan pulihkan mode terminal saat aplikasi keluar.
- Untuk setiap perubahan yang memengaruhi terminal, uji perilaku standar dan fitur tambahan yang relevan. Cakup beberapa keluarga terminal seperti Ghostty atau Kitty, xterm atau VTE, serta sesi tmux. Tambahkan tes regresi untuk variasi input yang ditemukan.
- Laporkan lingkungan yang diuji langsung, skenario yang hanya disimulasikan, dan keterbatasan yang belum diverifikasi. Pengujian urutan byte di tmux tidak membuktikan kompatibilitas langsung dengan emulator asalnya.
