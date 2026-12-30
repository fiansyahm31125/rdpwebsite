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

ShellCrab punya server MCP agar agen AI dapat melihat dan mengendalikan semua sesi yang sedang terbuka (RDP, VNC, Browser, Aplikasi Lokal, SSH, file, dan database). Bawaannya mati. Klik **MCP** di header, centang **Aktifkan MCP**, lalu salin perintah yang ditampilkan ke agen AI. Server hanya mendengarkan di `127.0.0.1` (port `4180`, atau port bebas berikutnya; ubah lewat `RDPWEBSITE_MCP_PORT`) dan membutuhkan token.

Agen bekerja di latar belakang. Sesi berlayar (RDP, VNC, Browser, Aplikasi Lokal) dikendalikan lewat screenshot `list_sessions`, `screenshot`, dan `act`: mengambil screenshot, menentukan titik, lalu mengeklik, mengetik, atau menggulir. Sesi lain tidak punya layar dan dikendalikan dengan memanggil fungsi sesi itu lewat alat `call_function` — misalnya `ssh.exec`/`ssh.write`/`ssh.read` untuk terminal SSH, `files.list`/`files.read`/`files.write`/`files.mkdir`/`files.rename`/`files.delete` untuk file, `db.tables`/`db.query`/`db.page`/`db.use_schema` untuk database, serta `browser.navigate`/`browser.tabs`/`browser.evaluate` dan `app.windows`/`app.select` untuk Browser dan Aplikasi Lokal. Daftar fungsi tiap sesi ditampilkan `list_sessions`. Jendela ShellCrab harus tetap berjalan.

Agar hemat token dan cepat, satu panggilan `act` dapat memuat banyak langkah, menunggu sampai layar tenang, lalu hanya mengirim bagian layar yang berubah. `screenshot` dengan `region` memperlihatkan satu area pada resolusi asli untuk membaca teks kecil.

Agen juga dapat memakai sandi dari [brankas sandi](#brankas-sandi) tanpa melihatnya: `list_sessions` menampilkan nama sandi yang diizinkan, lalu langkah `secret` pada `act` (atau `ssh.secret` di terminal) mengetiknya langsung ke sesi. Untuk aplikasi di luar sesi, alat `copy_secret` menaruh sandi di clipboard komputer ini selama 30 detik tanpa memperlihatkannya.

Batas keamanannya:

- Tidak ada alat untuk membaca profil, host, username, password, token, atau kunci privat, dan tidak ada field untuk itu pada laporan sesi. `call_function` menolak argumen berbentuk kredensial atau alamat koneksi di tingkat mana pun. Fungsi selalu berjalan pada sesi yang sudah terhubung di dalam komponen UI, jadi password yang di-setting (mis. pada profil SSH) tidak pernah dikirim ke atau diminta dari agen. Nilai password yang terdeteksi juga disaring dari hasil fungsi. Port MCP hanya melayani `/mcp`.
- Selama MCP aktif, clipboard yang memuat password koneksi tidak dikirim ke remote, karena agen dapat menempelkannya lalu membacanya.
- Navigasi browser lewat MCP hanya mengizinkan `http://`/`https://` (bukan `file://` atau `chrome://`), dan query database pada profil read-only ditolak bila mengubah data (gateway juga menegakkannya).
- Agen dapat membaca apa pun yang ada di dalam sesi yang terbuka: layar remote, isi terminal dan file, serta data database. Untuk Browser dan Aplikasi Lokal di komputer ini, agen hanya mengendalikan tab/jendela yang sedang terhubung, tetapi di dalamnya ia tetap dapat membuka halaman atau berkas lewat fungsi aplikasi itu sendiri. Aktifkan MCP hanya saat sesi yang memang ingin dikendalikan sedang terbuka.
- Password koneksi yang disimpan pada profil berada di berkas lokal tanpa enkripsi. Agen yang juga punya akses terminal atau file di komputer ini dapat membacanya tanpa lewat MCP. Untuk agen seperti itu, jangan simpan password di perangkat, atau jalankan agennya dengan akun pengguna atau komputer lain.

## Brankas sandi

Klik **Sandi** di header untuk menyimpan sandi: nama, username, sandi, situs, folder, catatan, dan favorit, dengan pencarian dan pembuat sandi acak. Sandi disalin dengan satu klik, tidak masuk riwayat clipboard Windows, dan dihapus dari clipboard setelah 30 detik.

- **Sandi utama** diminta sebelum isi brankas dibuka, dan dapat diganti, dimatikan, atau dinyalakan lagi di Pengaturan. Brankas terkunci sendiri setelah 15 menit tidak dipakai (dapat diubah).
- **Reset ke default** untuk sandi utama yang lupa: menjadi `shellcrab123`, isi brankas tetap ada. Segera ganti sesudahnya.
- **Log** mencatat reset, percobaan sandi yang salah, penggantian sandi utama, dan setiap pemakaian sandi oleh Anda atau AI. Log dapat dibaca saat brankas terkunci dan tidak memuat sandi, tetapi memuat nama entri.

Untuk AI: izin diatur per sandi. AI melihat nama, username, dan situs, bukan sandinya. Sandi yang muncul di jawaban MCP berupa teks disamarkan. Di sesi Browser sandi hanya diketik ke kolom password, dan hanya di situs yang diisikan pada entri; di terminal SSH hanya saat ada permintaan sandi. Sandi yang disalin AI tidak dikirim ke clipboard sesi RDP dan VNC, tetapi agen yang dapat menjalankan perintah di komputer ini dapat membaca clipboard-nya. Di RDP, VNC, dan jendela aplikasi biasa ShellCrab tidak dapat mengetahui kolom mana yang aktif, jadi AI yang mengetik ke kolom teks biasa dapat melihatnya di screenshot.

Isi brankas (`vault.json`) dienkripsi dengan AES-256-GCM. Karena sandi utama dapat direset, kuncinya juga disimpan dengan perlindungan akun Windows Anda. Artinya sandi utama melindungi dari orang atau AI yang memakai ShellCrab, bukan dari program yang berjalan dengan akun Windows yang sama. Di macOS dan Linux salinan kunci itu tidak dienkripsi, hanya dibatasi untuk akun Anda.
