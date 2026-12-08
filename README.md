# RDP Workspace

Klien Remote Desktop berbasis web untuk satu pengguna. Backend Rust/Axum melayani frontend React/Vite dan menjadi gateway RDCleanPath. IronRDP WebAssembly menjalankan sesi dari browser. Aplikasi mendengarkan di `127.0.0.1` saja.

## Jalankan di Windows

Butuh Node.js/npm dan Rust stable 1.94 atau lebih baru. Gunakan PowerShell.

```powershell
cd D:\github\rdpwebsite
npm ci
npm run build
cargo run --locked
```

Buka [http://127.0.0.1:4175](http://127.0.0.1:4175) dan pilih **Koneksi baru**. Isi hostname atau IP komputer tujuan, port RDP (biasanya 3389), dan username. Jika perlu, isi domain Windows. Simpan, pilih profil, lalu ketik password RDP. Klik tab sesi untuk beralih dan tombol × untuk memutus sesi.

Pemasangan awal mengunduh dependensi. Setelah build, aset web dan WebAssembly dilayani dari disk lokal. Komputer tujuan harus mengaktifkan Remote Desktop dan dapat dijangkau dari PC ini, misalnya lewat LAN atau VPN. Jika port web 4175 terpakai, jalankan `$env:RDPWEBSITE_PORT = '4176'` sebelum `cargo run --locked` dan buka alamat yang ditampilkan terminal.

Profil tersimpan di penyimpanan browser untuk alamat dan port tersebut. Password hanya digunakan selama sesi di memori. Sertifikat host divalidasi terhadap trust store sistem. Untuk sertifikat self-signed, minta fingerprint SHA-256 dari admin host lewat kanal tepercaya dan masukkan ke profil. Fingerprint harus dihitung dari sertifikat RDP yang digunakan host, sebagai SHA-256 atas DER sertifikat, sebanyak 64 digit heksadesimal. Tombol **Ambil fingerprint dari host** membaca sertifikat yang ditawarkan host tanpa menggunakan kredensial RDP. Cocokkan hasilnya dengan informasi dari host atau admin sebelum memilih **Gunakan fingerprint ini**, lalu simpan profil. Jika sertifikat berganti, verifikasi fingerprint baru sebelum memperbarui profil.

Terminal Rust menampilkan detail jika DNS, koneksi langsung, negosiasi keamanan, atau validasi sertifikat gagal.
