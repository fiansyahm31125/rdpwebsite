# RDP Workspace

Klien Remote Desktop (RDP & VNC) berbasis web dan desktop untuk satu pengguna. Backend Rust/Axum melayani frontend React/Vite, menjadi gateway RDCleanPath untuk RDP, dan menjadi relay WebSocket-TCP untuk VNC. IronRDP WebAssembly menjalankan sesi RDP dan noVNC menjalankan sesi VNC dari browser atau aplikasi desktop. Aplikasi mendengarkan di `127.0.0.1` saja.

## Jalankan di Windows

Butuh Node.js/npm dan Rust stable 1.94 atau lebih baru. Gunakan PowerShell.

```powershell
cd D:\github\rdpwebsite
npm ci
npm run build
cargo run --locked
```

Buka [http://127.0.0.1:4175](http://127.0.0.1:4175) (atau jalankan aplikasi desktop Tauri lewat `npm run tauri build`) dan pilih **Koneksi baru**. Di aplikasi desktop juga tersedia tombol **Web Mode** pada header untuk menyalakan server web lokal (`127.0.0.1` saja, tidak dapat diakses dari luar/publik VPS) dan menampilkan port (`localhost:<port>`) yang bisa langsung diklik untuk membuka aplikasi di browser lokal. Pilih protokol **RDP (Windows)** atau **VNC**, lalu isi hostname/IP dan port tujuan (default `3389` untuk RDP atau `5900` untuk VNC). Untuk RDP, isi username (dan domain Windows bila perlu). Untuk VNC, tersedia opsi **Lewat SSH Tunnel** (isi username SSH, port SSH default `22`, dan port VNC server seperti `5900`/`5901` sehingga tidak perlu membuka PuTTY manual), **Mode lihat saja (View-only)**, serta password SSH/VNC saat menghubungkan. Simpan, pilih profil, lalu klik tab sesi untuk beralih dan tombol × untuk memutus sesi.

Pemasangan awal mengunduh dependensi. Setelah build, aset web dan WebAssembly dilayani dari disk lokal. Komputer tujuan harus mengaktifkan Remote Desktop dan dapat dijangkau dari PC ini, misalnya lewat LAN atau VPN. Jika port web 4175 terpakai, jalankan `$env:RDPWEBSITE_PORT = '4176'` sebelum `cargo run --locked` dan buka alamat yang ditampilkan terminal.

Profil tersimpan di penyimpanan browser untuk alamat dan port tersebut. Password hanya digunakan selama sesi di memori secara default, atau dapat disimpan secara opsional di perangkat melalui **Simpan password di perangkat ini**. Pengaturan mode warna (Sistem/Gelap/Terang) dan 11 gaya tema tampilan tersedia melalui tombol **Tema** di header. Sertifikat host divalidasi terhadap trust store sistem. Untuk sertifikat self-signed, minta fingerprint SHA-256 dari admin host lewat kanal tepercaya dan masukkan ke profil. Fingerprint harus dihitung dari sertifikat RDP yang digunakan host, sebagai SHA-256 atas DER sertifikat, sebanyak 64 digit heksadesimal. Tombol **Ambil fingerprint dari host** membaca sertifikat yang ditawarkan host tanpa menggunakan kredensial RDP. Cocokkan hasilnya dengan informasi dari host atau admin sebelum memilih **Gunakan fingerprint ini**, lalu simpan profil. Jika sertifikat berganti, verifikasi fingerprint baru sebelum memperbarui profil.

Terminal Rust menampilkan detail jika DNS, koneksi langsung, negosiasi keamanan, atau validasi sertifikat gagal.

## Kendalikan sesi lewat agen AI (MCP)

ShellCrab punya server MCP agar agen AI dapat melihat dan mengendalikan sesi RDP atau VNC yang sedang terbuka. Bawaannya mati. Klik **MCP** di header, centang **Aktifkan MCP**, lalu salin perintah yang ditampilkan ke agen AI. Server hanya mendengarkan di `127.0.0.1` (port `4180`, atau port bebas berikutnya; ubah lewat `RDPWEBSITE_MCP_PORT`) dan membutuhkan token.

Agen bekerja di latar belakang: mengambil screenshot, menentukan titik, lalu mengeklik, mengetik, atau menggulir. Alatnya `list_sessions`, `screenshot`, dan `act`. Jendela ShellCrab harus tetap berjalan.

Agar hemat token dan cepat, satu panggilan `act` dapat memuat banyak langkah, menunggu sampai layar tenang, lalu hanya mengirim bagian layar yang berubah. `screenshot` dengan `region` memperlihatkan satu area pada resolusi asli untuk membaca teks kecil.

Batas keamanannya:

- Tidak ada alat untuk membaca profil, host, username, atau password. Port MCP hanya melayani `/mcp`.
- Selama MCP aktif, clipboard yang memuat password koneksi tidak dikirim ke remote, karena agen dapat menempelkannya lalu membacanya.
- Sesi menuju komputer yang menjalankan ShellCrab, serta Browser, Aplikasi Lokal, SSH, file, dan database, tidak dapat dikendalikan lewat MCP.
- Agen dapat membaca apa pun yang tampil di layar remote.
- Password tersimpan berada di berkas lokal tanpa enkripsi. Agen yang juga punya akses terminal atau file di komputer ini dapat membacanya tanpa lewat MCP. Untuk agen seperti itu, jangan simpan password di perangkat, atau jalankan agennya dengan akun pengguna atau komputer lain.
