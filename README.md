# CupDash — แดชบอร์ดเจ้าของระบบ CupCare (Rust)

แดชบอร์ดสำหรับเจ้าของเครื่องรับแก้ว อ่านฐานข้อมูล PostgreSQL ตัวเดียวกับแอปผู้ใช้
([devteerapol/CupCare](https://github.com/devteerapol/CupCare)) โดยไม่ต้องแก้แอปผู้ใช้

- **Rust (Axum + sqlx)**: ได้ไฟล์ binary ไฟล์เดียว ที่ฝังหน้าเว็บไว้ข้างใน ใช้ RAM ราว 10 MB
- **Real-time**: ติดตั้ง trigger `pg_notify` ในฐานข้อมูลเอง แล้วส่งต่อให้หน้าเว็บผ่าน Server-Sent Events
  ข้อมูลจะเด้งขึ้นทันทีไม่ว่ามาจากแอปมือถือ, ESP32 หรือแก้ใน Adminer
  ถ้าติดตั้ง trigger ไม่ได้ (สิทธิ์ไม่พอ) จะตรวจการเปลี่ยนแปลงทุก 5 วินาทีแทน
- **หน้าเว็บ**: Vanilla JS ไม่มีไลบรารี กราฟวาดด้วย SVG เอง ตัวเลขและกราฟเปลี่ยนค่าแบบ animate
  มีโหมดสว่าง/มืด และใช้บนมือถือได้
- **เข้าสู่ระบบ**: ใช้รหัสผ่านเดียว (`ADMIN_PASSWORD`) เก็บ session ไว้ในคุกกี้ HttpOnly

## หน้าจอมีอะไรบ้าง

| ส่วน | ข้อมูล |
| --- | --- |
| ตัวเลขสรุป | แก้วที่รับ, สมาชิกที่ใช้งาน, คะแนนที่ถูกใช้ (เทียบกับช่วงก่อนหน้า), คะแนนคงค้างในระบบ |
| แก้วที่รับต่อวัน | กราฟพื้นที่ ชี้ดูรายวันได้ และกดดูเป็นตารางได้ |
| ช่วงเวลาที่มีคนใช้เครื่อง | Heatmap แยกตามวันในสัปดาห์และชั่วโมง |
| ความเคลื่อนไหวล่าสุด | ฟีด real-time ของการแลกแก้วและการใช้คะแนน |
| เครื่องรับแก้ว / สิทธิประโยชน์ / ระดับสมาชิก | สรุปตามเครื่อง, รางวัลยอดนิยม, จำนวนสมาชิกแต่ละระดับ |
| สมาชิก | ค้นหาและเรียงลำดับ: แก้ว, คะแนนที่ได้, ใช้ไป, คงเหลือ, ใช้งานล่าสุด |

เลือกช่วงเวลาได้ 7 / 30 / 90 วัน (นับตามเวลาไทย)

## รันในเครื่อง (พัฒนา)

```bash
cp .env.example .env   # แก้ค่าให้ตรงกับฐานข้อมูล
cargo run --release    # -> http://localhost:3001
```

ต้องเปิดแอป CupCare (`server.js`) ให้สร้างตารางในฐานข้อมูลก่อน 1 ครั้ง แดชบอร์ดจะรอจนกว่าตารางพร้อม

## Deploy บน LXC 100 (Debian)

### 1. ติดตั้ง Rust และ build (ครั้งแรกใช้เวลาประมาณ 5–10 นาที)

การ compile ใช้ RAM และดิสก์ค่อนข้างมาก ควรมีดิสก์ว่างอย่างน้อย **3 GB** และ RAM **2 GB**
ถ้า LXC มี RAM น้อยกว่านี้ ให้เพิ่มชั่วคราวใน Proxmox (Resources → Memory) แล้วค่อยลดกลับหลัง build เสร็จ

```bash
apt install -y build-essential pkg-config git curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"

cd /opt
git clone <URL ของ repo cupdash> cupdash   # หรือคัดลอกโฟลเดอร์ขึ้นมาด้วย scp
cd /opt/cupdash
cargo build --release
install -m 755 target/release/cupdash /usr/local/bin/cupdash
```

build เสร็จแล้วลบโฟลเดอร์ `target/` ทิ้งได้ (`cargo clean`) เพื่อคืนพื้นที่ราว 1–2 GB

### 2. ตั้งค่า

```bash
cd /opt/cupdash
cp .env.example .env
nano .env            # ADMIN_PASSWORD, PGHOST, PGUSER, PGPASSWORD
useradd --system --no-create-home cupdash
chown root:cupdash .env && chmod 640 .env
```

ลองรันก่อน 1 ครั้ง ต้องเห็น `[db] ready` และ `ติดตั้ง trigger แล้ว`:

```bash
sudo -u cupdash /usr/local/bin/cupdash
# อีกหน้าต่าง: curl localhost:3001/api/health   -> {"ok":true,"db":"up"}
```

> ถ้าขึ้นว่า `ติดตั้ง trigger ไม่ได้` แปลว่า user ฐานข้อมูลไม่ได้เป็นเจ้าของตาราง แดชบอร์ดยังใช้ได้ แต่อัปเดตทุก 5 วินาทีแทนแบบทันที
> ให้ใช้ user เดียวกับที่แอป CupCare ใช้สร้างตาราง (`cupcare`)

### 3. ให้รันตลอดเวลาด้วย systemd

```bash
cp /opt/cupdash/cupdash.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now cupdash
systemctl status cupdash
journalctl -u cupdash -f      # ดู log
```

### 4. Cloudflare Tunnel + Access

- เพิ่ม Public Hostname: `dash.starxsystems.com` → `http://<IP LXC 100>:3001`
- **แนะนำให้ครอบด้วย Cloudflare Access (Google Login)** ให้เฉพาะอีเมลเจ้าของเข้าได้
  จะได้ป้องกัน 2 ชั้น คือ Google Login และรหัสผ่านของแดชบอร์ด
- SSE ผ่าน Cloudflare Tunnel ได้เลย แดชบอร์ดส่ง keep-alive ทุก 15 วินาที กันการเชื่อมต่อถูกตัด

### อัปเดตเวอร์ชัน

CT 100 มี RAM 1 GB / 1 core คอมไพล์ Rust ช้าและอาจ RAM ไม่พอ — แนะนำให้ build บนคอมแล้วส่งไฟล์เดียวขึ้นไป
(build เป็น static binary แบบ musl รันได้ทุก Debian ไม่ขึ้นกับเวอร์ชัน glibc)

```bash
# บนคอม (WSL Ubuntu) — ครั้งแรก: rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
scp target/x86_64-unknown-linux-musl/release/cupdash root@<IP pve>:/root/cupdash-linux

# บนเครื่องแม่ pve
pct push 100 /root/cupdash-linux /usr/local/bin/cupdash --perms 755
pct exec 100 -- systemctl restart cupdash
```

หรือ build ใน CT 100 เองก็ได้ (ช้ากว่า):

```bash
cd /opt/cupdash && git pull && cargo build --release
install -m 755 target/release/cupdash /usr/local/bin/cupdash
systemctl restart cupdash
```

## สิ่งที่แดชบอร์ดเพิ่มลงฐานข้อมูล

แดชบอร์ดอ่านข้อมูลอย่างเดียว มีเพิ่มแค่ฟังก์ชัน `cupdash_notify()` กับ trigger ชื่อ `cupdash_notify`
บนตาราง `cup_returns`, `redemptions`, `users`, `rewards` ซึ่งทำแค่ส่งสัญญาณแจ้งเปลี่ยน ไม่แก้ข้อมูล
ถ้าต้องการลบออก:

```sql
DROP TRIGGER IF EXISTS cupdash_notify ON cup_returns;
DROP TRIGGER IF EXISTS cupdash_notify ON redemptions;
DROP TRIGGER IF EXISTS cupdash_notify ON users;
DROP TRIGGER IF EXISTS cupdash_notify ON rewards;
DROP FUNCTION IF EXISTS cupdash_notify();
```
