# a7c-airdrop

**适用于索尼 α7C 一代（`ILCE-7C` FW `2.00`）的机内原生 Apple AirDrop 隔空投送插件**

<p align="center">
  <img src="docs/images/cover.jpg" alt="索尼 α7C 实现隔空投送" width="420">
</p>

无需安装手机 App、无需切换 Wi-Fi 热点、**零改写相机固件 / Flash**——开机即用，在相机回放照片或视频时直接按 **`Fn`**，即可将单张、多张、**连拍组**照片（**JPEG / RAW `.ARW` / `.HIF`**）或 **视频（XAVC S `.MP4` / `.MOV` / AVCHD `.MTS`）** 通过原生 Apple AirDrop（BLE 唤醒 + 5 GHz AWDL + HTTPS/TLS）直接发送到 iPhone / iPad / Mac。

## 实机效果预览

| 回放按 `Fn` 呼出隔空投送菜单 | 全屏回放多选（最多 64 张） | 自动双频搜索附近 Apple 设备 |
| :---: | :---: | :---: |
| ![隔空投送菜单](docs/images/menu.jpg) | ![全屏多选回放](docs/images/multiselect.jpg) | ![搜索接收设备](docs/images/browse.jpg) |

---

## 核心特性

- **零刷机、纯 SD 卡运行 & 开机自动启用**：仅在 SD 卡存放两个文件（`SD:/mods/AirDrop.mod` 与 `SD:/airdrop/a7c-airdrop`），运行时全部在易失性内存 `tmpfs` 中执行，拔卡重启即完全还原；基于 `FLAG_AUTO_ON`（配合 `sony-a7c-open-plugin v1.2.0+`），冷启动后按一次 `MENU` 唤醒底座即自动开启，无需进 Mods 菜单手动开关。
- **照片 & 视频全格式支持**：支持 **JPEG / RAW (`.ARW`) / `.HIF`** 以及 **Sony XAVC S (`.MP4`) / `.MOV` / AVCHD (`.MTS`)** 视频；视频自动提取 `M4ROOT/THMBNL/*T01.JPG` 缩略图并叠加播放角标作为 iOS 弹窗预览，流式传输大文件不占内存，且全程支持 `MENU` 随时取消。
- **连拍组（Burst Group）一键发送**：回放中停在连拍堆叠封面上按 `Fn` 时，自动扫描同组连拍张数，提供 **「发送本组连拍（N 张）」** 与 **「仅发送封面首张」** 快捷选项。
- **记住上次目标 & 极速直连**：发送成功后自动记住目标设备（MAC、5 GHz 信道、AWDL 名称与设备类型），下次按 `Fn` 优先精准探测目标设备、自动跳过无关设备并零点击发起传输；按 `▼` 或 5 秒未发现自动切回完整设备列表（亦支持可选 `SD:/airdrop/target.txt` 实现冷启动默认直连）。
- **索尼原生风格 UI & 全向自动旋转（0° / 90° / 180° / 270°）**：基于机内 `libObj.so` 原生控件（`GEN_BarImage` 原厂进度条、`GEN_Icon` 阿尔法橙焦点条/底栏、原生 1:1 字体与带投影回放 HUD）；结合机身姿态与三轴电子水平仪，在横屏、左右竖屏及 180° 倒置下自动旋转界面、文字与方向键。
- **单张直发 & 全屏回放多选（最多 64 项）**：支持在全屏回放界面正常左右翻片，`OK` 勾选/取消、`Fn` 一键进入发送。
- **原生 iOS 预览体验 + 提示音 + 实时 ETA**：自动从 EXIF/视频缩略图编码 Apple `.jp2`（多图发送自动合成 **Apple 风格 2~3 张扇形叠加预览图**）；传输中实时显示 `MB/s` 网速与预计剩余时间（ETA），完成/失败触发相机原生提示音（Beep）。
- **自动双频协商（5 GHz 优先）**：自动检测并接入周围 Apple 设备的 AWDL 信道（优先 5 GHz 40 MHz 信道 `149` / `44`，必要时自动由 2.4 GHz `ch 6` 升级至 5 GHz），实测连续稳定传输约 **1.15 MB/s**（受限于机身 BCM4339 1×1 单流硬件上限）。
- **传输防自动关机（APO 锁）与电源安全**：通过 `UpmWrapper::SetDisableAutoPowerOff` 在传输期间自动屏蔽机身自动休眠，传完/取消后立即恢复原有设置并关闭 Wi-Fi；在 Mods 菜单关闭 AirDrop 时会优雅停止后台守护进程并释放内存（支持免重启热更新 `a7c-airdrop`）。

---

## 兼容性与前置要求

| 项目 | 要求 |
| :--- | :--- |
| **相机型号** | Sony α7C Mark I（`ILCE-7C`） |
| **固件版本** | **仅支持 FW `2.00`**（`/version.txt == 39119_05.2021111501`，插件内置了 FW `2.00` 函数偏移与钩子校验） |
| **前置引导** | **必须先安装 [sony-a7c-open-plugin](https://github.com/waisiwei17/sony-a7c-open-plugin)**（推荐 **`v1.2.0+`**，支持开机自动启用 `AirDrop` 插件） |
| **接收端设备** | iPhone / iPad / Mac，需在「隔空投送」设置中开启 **「对所有人开放 10 分钟」** |

> ⚠️ **注意**：切勿将本插件直接用于非 `ILCE-7C FW 2.00` 固件的机型，不同固件版本的 `libObj.so` / `viewUnified2.so` 地址偏移不同。

---

## 安装到 SD 卡

1. **安装前置引导**：先按照 **[waisiwei17/sony-a7c-open-plugin](https://github.com/waisiwei17/sony-a7c-open-plugin)** 的说明完成 α7C 的 SD 卡插件框架部署，并确认相机菜单中已经能看到 Mods 插件列表。
2. 从源码编译（见下方「从源码编译」），或从 Release 获取编译好的两个文件：
   - `mods/AirDrop.mod`（~40 KB，SMOD v2 机内插件）
   - `airdrop/a7c-airdrop`（~2.2 MB，静态 ARMv7 musl AirDrop 引擎）
3. 将它们复制到 SD 卡根目录（保留原有 `sony-a7c-open-plugin` 文件与其它 `.mod` 插件，或运行脚本自动校验写入）：
   ```text
   SD:/
   ├── mods/
   │   └── AirDrop.mod
   └── airdrop/
       ├── a7c-airdrop
       └── target.txt       # 可选：第一行写入默认接收设备名（如 iPhone 名），冷启动首张即极速直连
   ```
   也可使用内置脚本自动校验 SHA-256 并写入已挂载的 SD 卡：
   ```bash
   python3 scripts/prepare_sd_airdrop.py --sd-dir /Volumes/Untitled
   ```
4. 安全弹出 SD 卡并插入相机，重新装电池冷启动后等待约 10～20 秒，**按一下 `MENU` 键（唤醒 `sony-a7c-open-plugin` 底座加载插件）再退出**，`AirDrop` 就会自动生效，无需进 Mods 菜单手动开关（后续也可随时在 **MENU → Mods → `AirDrop`** 中手动开关）。

---

## 机内使用方式

1. 接收端（iPhone / iPad / Mac）打开 **隔空投送 → 对所有人开放 10 分钟**。
2. 相机进入 **回放模式**，翻看任意照片、视频或连拍组后按 **`Fn`** 键打开隔空投送菜单：
   - **发送当前影像（或 `发送本组连拍 (N 张)`）**：发送当前照片/视频或整组连拍；若已记住上次目标设备，会显示 `→ <设备名>` 并在按下 `OK` 后极速直连自动发送。
   - **选择多项影像**：进入全屏回放多选模式（`◀▶` 切换照片/视频，`OK` 勾选/取消，`Fn` 开始发送，`MENU` 退出，最多 64 项）。
   - **发送已选影像 (N 项)**：批量发送已勾选列表中的所有照片与视频。
   - **取消全部选择**：清空当前勾选队列。
3. **选择接收设备**：
   - 首次发送（或在极速直连时按 **`▼`** 切换设备）会展示附近所有 Apple 设备，按 **`▲▼`** 选择后按 **`OK`** 发起传输；
   - 后续发送同一设备会自动锁定信道并跳过选择直接弹窗，只需在 Apple 设备上点击 **接受**。
4. 传输过程中可实时查看进度条、速率（`MB/s`）与预计剩余时间（`剩余 X秒`），传完伴随原生提示音，按 **`OK`** 确认即可（Wi-Fi 自动关闭、节电定时自动恢复）。

---

## 架构概览

```text
+-----------------------------------------------------------------------+
|  av-cam.bin (Sony ILCE-7C FW 2.00)                                    |
|  └── SD:/mods/AirDrop.mod  (freestanding ARMv7 Thumb-2 SMOD v2)       |
|       ├── Hooks: EventManager (Fn/OK/MENU/▲▼) & Fsys_Open (当前照片)   |
|       ├── Native UI: libObj.so (GEN_BarImage / GEN_Icon / GEN_Label)  |
|       ├── Power: UpmWrapper APO wake-lock (传输期间屏蔽自动节电关机)   |
|       └── Worker thread: 通过 libInfraFsys 64KB 流式读取照片原字节     |
|                 │  Unix Domain Socket (/tmp_network/airdrop/ctl.sock) |
|                 ▼                                                     |
|  /tmp_network/airdrop/a7c-airdrop  (静态 ARMv7 musl Rust 守护进程)     |
|       ├── wifi.rs  : 通过索尼 R_WLAN IPC 启停 BCM4339 & 配置 IBSS/5G  |
|       ├── wake.rs  : /dev/ttyBT 原生 HCI BLE Apple AirDrop 唤醒广播    |
|       ├── radio.rs : nl80211 + AF_PACKET + Broadcom actframe ioctl    |
|       ├── link.rs  : owly-awdl 状态机 + 信道/速率自适应 (tune.rs)      |
|       ├── relay.rs : AWDL-aware TCP split-proxy 中继 (抗跳频 RTO)      |
|       ├── tunnel.rs: /dev/net/tun IPv6 link-local (awdl0)             |
|       └── airdrop.rs + archive.rs + tls.rs:                           |
|            TLS 1.2 + /Discover /Ask /Upload + 多图叠加 .jp2 缩略图     |
+-----------------------------------------------------------------------+
```

### 目录结构

```text
.
├── Cargo.toml                 # Rust 引擎依赖与发布构建配置
├── Cargo.lock
├── Dockerfile.build           # ARMv7 musl + Clang/LLD 交叉编译环境
├── mod/
│   ├── a7c_airdrop_mod.c      # SMOD v2 机内插件主逻辑（UI / 钩子 / IPC / APO 锁）
│   ├── a7c_hooks.S            # Thumb-2 钩子跳板
│   ├── bssaddr.c              # PIE BSS 基址定位辅助
│   ├── div.c                  # freestanding ARMv7 软除法辅助
│   ├── zvc_sd.h               # libInfraFsys 接口定义与 UTF-8 辅助
│   ├── mod_v2.ld              # SMOD v2 链接脚本
│   ├── build_mod.py           # SMOD v2 构建入口
│   ├── pack_smod.py           # SMOD v2 打包与 FNV-1a / RLC1 校验器
│   └── reference_layout_a7c200.txt
├── src/
│   ├── main.rs                # CLI 与守护进程入口（含 OOM score 配置）
│   ├── daemon.rs              # Unix socket 控制面与流式文件接收
│   ├── airdrop.rs             # AirDrop 协议（/Discover /Ask /Upload）与 .jp2 缩略图合成
│   ├── archive.rs             # 流式 CPIO/Gzip 归档封装
│   ├── wifi.rs                # Sony R_WLAN IPC 启停与 BCM4339 5G/2.4G 配置
│   ├── wake.rs                # /dev/ttyBT BLE AirDrop 唤醒信标
│   ├── radio.rs               # Broadcom nl80211 / actframe / AF_PACKET 底层收发
│   ├── link.rs                # AWDL 链路调度与信道同步
│   ├── relay.rs               # AWDL 感知 TCP 分段代理中继
│   ├── tcp.rs                 # 轻量 IPv6/TCP 报文解析与构造
│   ├── tls.rs                 # rustls TLS 1.2 客户端（无系统 CA 依赖）
│   ├── tune.rs                # 发送速率自适应器
│   ├── tunnel.rs              # TUN/SIT IPv6 虚拟网卡
│   └── sys.rs                 # Linux ioctl / 底层系统调用封装
└── scripts/
    ├── build.sh               # Docker 一键全量编译 + SMOD 校验 + dist 打包
    └── prepare_sd_airdrop.py  # 校验并将产物写入 dist/ 或 SD 卡
```

---

## 从源码编译

前置依赖：**Docker** 与 **Python 3**（macOS / Linux 均可）。

```bash
# 一键编译 a7c-airdrop + AirDrop.mod 并生成校验后的 dist/ 目录
./scripts/build.sh
```

构建完成后，产物位于 `dist/mods/AirDrop.mod` 和 `dist/airdrop/a7c-airdrop`。如需直接部署到已挂载的 SD 卡：

```bash
python3 scripts/prepare_sd_airdrop.py --sd-dir /Volumes/Untitled
```

---

## 已知限制与说明

- **传输速率**：在 5 GHz 40 MHz（`ch 149` / `ch 44`）下连续传图均速约 **1.15 MB/s**（单张 2 MB JPG 约 2 秒，24 MB ARW 约 20 秒）。受限于 α7C 内置 Broadcom BCM4339（1×1 单流且固件未开放 A-MPDU ADDBA 协商）及 AWDL 时隙占空比，这是该硬件在 AWDL 下的实际稳定上限。
- **Mac Wi-Fi 干扰**：向部分 Mac 发起 AWDL 通信时，Mac 的 Wi-Fi 在并发切信道期间可能出现短暂波动；日常最推荐发送到 **iPhone / iPad**。
- **免责声明**：本项目仅做技术研究与学习交流，尽管全程零刷写机身固件，但运行第三方机内插件仍有潜在风险，请自行评估并备份重要照片。

---

## 参考项目、致谢与协议

本项目的实现建立在以下优秀开源项目与社区研究之上，特此致谢：

- **[waisiwei17/sony-a7c-open-plugin](https://github.com/waisiwei17/sony-a7c-open-plugin)**：Sony α7C（`ILCE-7C FW 2.00`）免刷机 SD 卡 SMOD v2 插件框架与运行前置环境。
- **[ahonn/GRKit](https://github.com/ahonn/GRKit)**：理光 GR 系列相机免刷机插件套件；本项目的 Broadcom `bcmdhd` IBSS/`actframe` 链路层接入、AWDL 感知 TCP split-proxy 中继（`src/relay.rs`）以及速率自适应（`src/tune.rs`）架构均深度参考了其相机端 AirDrop 实现。
- **[t4t5/owly](https://github.com/t4t5/owly)**：纯 Rust 实现的 AWDL（`owly-awdl`）与 Apple AirDrop（`owly-airdrop`）核心协议库。
- **[seemoo-lab/opendrop](https://github.com/seemoo-lab/opendrop)** & **[seemoo-lab/owl](https://github.com/seemoo-lab/owl)**：开源 Apple AirDrop 与 Linux AWDL 协议逆向研究与参考实现。
- **[ma1co/Sony-PMCA-RE](https://github.com/ma1co/Sony-PMCA-RE)**：索尼相机 USB 服务模式与系统研究工具（用于开发期只读硬件探测与调试）。

本项目采用 **[AGPL-3.0-only](https://www.gnu.org/licenses/agpl-3.0.html)** 开源协议（与上游 `owly` 及相关组件保持一致）。
