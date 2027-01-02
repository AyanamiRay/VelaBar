# Kora Desktop Ecosystem 完整架构与体验设计方案（纯 Wayland 原生 · 单仓 Monorepo · 最终封版）

> **项目仓库与发行规范**
>
> * **统一单仓库（Cargo Workspace Monorepo）**：[`https://github.com/AyanamiRay/Kora-Desktop-Ecosystem.git`](https://github.com/AyanamiRay/Kora-Desktop-Ecosystem.git)
> * **分包、私有共享库与元包发行**：单仓构建同时产出独立 `.deb`（`kora-bar`、`kora-shell`、`kora-ai` 等，支持按需单装）与全家桶元包（`kora-suite`）；通过将 `kora-kit` 编为内部私有共享库（`/usr/lib/kora/libkora_kit.so`，`RPATH=$ORIGIN/../lib/kora`）供独立二进制链接，**既 100% 共享 `.text` 代码页拿到极低 PSS，又保留每个组件独立的 `/proc/<pid>/exe` 路径、独立的 KWin 特权 `.desktop` 与独立的 `systemd` 沙箱边界**（彻底规避 Multicall 导致的特权扩散与 `exe` 鉴权冲突）。
> * **统一系统路径**：
>   * 配置根目录：`~/.config/kora/`（下分 `bar.toml`、`shell.toml`、`hosts.toml`、`theme.toml`、`ai.toml`、`widgets.toml`、`snippets.toml` 等）
>   * 运行时与 IPC：`$XDG_RUNTIME_DIR/kora/`（强制 `0700`，按 `$WAYLAND_DISPLAY` 隔离）
>   * 共享磁盘缓存：`$XDG_CACHE_HOME/kora/`（字体 `face_index` 缓存与原子 `rename` 替换的只读 `mmap` 图标图集 `icons.atlas`，防 `SIGBUS`）
>   * 数据与历史存储：`~/.local/share/kora/`（统一加密 Vault、`ai_history.jsonl` 等）
>   * KWin / Portal 特权 `.desktop` 总表：
>     * `/usr/share/applications/kora-bar.desktop`（`Exec=/usr/bin/kora-bar`，声明 `X-KDE-Wayland-Interfaces=org_kde_plasma_window_management,org_kde_plasma_virtual_desktop_management`）
>     * `/usr/share/applications/kora-shot.desktop`（`Exec=/usr/bin/kora-shot`，声明 `X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2`）
>     * `/usr/share/applications/io.kora.KoraShell.desktop`（`Exec=/usr/bin/kora-shell`，满足 `GlobalShortcuts` Portal `app_id` 校验）

> \[!IMPORTANT\] **四大工程基石**
>
> 1. **100% 纯 Wayland 原生，零 X11 历史包袱**：完全基于纯 Rust `wayland-client` + `smithay-client-toolkit` + `calloop` 构建（零 `libX11` / `libxcb` / GTK / Qt 依赖），**一等公民聚焦 KDE Plasma 6（KWin Wayland）与 Hyprland / Sway**，顺带兼容所有标准协议合成器；支持“渐进共存”与“彻底屏蔽 `plasmashell`（Pure KWin）”双模式一键无损切换。
> 2. **业务代码 100% 内存安全**：全部业务 crate 与 app 强制 `#![forbid(unsafe_code)]`；仅将 Rust 标准库与 OS 固有为 `unsafe` 的系统原语（只读字体/图集 `mmap`、密钥页 `mlock` + `MADV_DONTDUMP`、回滚池 `madvise`、`malloc_trim`、`RLIMIT_CORE=0`、`memfd F_SEAL_*`、PTY `setsid` + `TIOCSCTTY`、PAM 认证调用）收敛于 `< 150` 行的极薄隔离层 `kora-sys`（及 `klk-sys`）。
> 3. **顺应硬件与内核的自然性能哲学**：拒绝“为省百 KB 反复缩容折腾分配器、或空闲跑高频动画唤醒 CPU”的强行优化；利用单实例多窗口共享、显示差值门控（Display-Diff Gate）、隐藏即销毁 `wl_buffer`（0 SHM）、只读 `mmap` 图标图集、息屏彻底 `0` 唤醒与合成器原生能力，达成**极低物理内存与真正的 `0 Hz` 静止功耗**。
> 4. **Debian 零命令冲突 & 默认全英文（`en`）热切中文（`zh`）**：严禁使用 `ksh`（冲突 `/usr/bin/ksh`）、`knotify`（冲突 KDE 历史服务）、`vlock`/`klock` 等冲突命名；界面、CLI 与 `README.md` 默认均为地道英文（`en`），支持零分配静态词典一键热切中文（`zh`）并全家族自动同步。

---

## 1. 全家桶组件矩阵与 Debian 命名避坑规范

| 组件名 | Debian 包名 | 主命令 | 安全短别名 | 替换的 KDE 组件 / 定位 | 运行形态 | 常态 `VmRSS` 红线 | 命名避坑说明 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`KoraBar`** | `kora-bar` | `kora-bar` | **`kbar`** | Plasma 面板与微件 | 常驻守护 | `<= 8.5 MiB`（`1080p`） | 无冲突 |
| **`KoraShell`** | `kora-shell` | `kora-shell` | **`kshell`** | Konsole / Yakuake | 单实例多窗 | 首窗 `<= 16 MiB` | **严禁使用 `ksh`**（冲突 `/usr/bin/ksh`） |
| **`KoraLaunch`** | `kora-launch` | `kora-launch` | **`klaunch`** | KRunner / Kickoff | 常驻（0 SHM）或冷启 | 驻留 `<= 4.5 MiB` | 无冲突 |
| **`KoraShot`** | `kora-shot` | `kora-shot` | **`kshot`** | Spectacle 截图工具 | 按需启动，用完即退 | 空闲 `0 MiB`（截屏 `<= 18 MiB`） | 无冲突 |
| **`KoraNotify`** | `kora-notify` | `kora-notify` | **`kntf`** | Plasma 通知中心 | 常驻守护（可选合入 `kora-daemon`） | 空闲 `<= 4.0 MiB` | 避开 KDE 历史 `knotify` 命名 |
| **`KoraClip`** | `kora-clip` | `kora-clip` | **`kclip`** | Klipper 剪贴板 | 常驻守护（可选合入 `kora-daemon`） | 空闲 `<= 3.5 MiB` | 无冲突 |
| **`KoraOSD`** | `kora-osd` | `kora-osd` | **`kosd`** | Plasma 音量/亮度 OSD | 常驻守护（可选合入 `kora-daemon`） | 空闲 `<= 3.0 MiB` | 无冲突 |
| **`KoraPolkit`** | `kora-polkit` | `kora-polkit` | **`kpolkit`** | `polkit-kde-agent` | 常驻守护（0 SHM，独立隔离） | 空闲 `<= 3.5 MiB` | 无冲突 |
| **`KoraLock`** | `kora-lock` | `kora-lock` | **`klk`** | `kscreenlocker` | 闲置监听 / 锁屏按需（独立隔离） | 监听 `<= 2.5 MiB` | 避开 `vlock` / `klock` |
| **`KoraWall`** | `kora-wall` | `kora-wall` | **`kwall`** | Plasma 桌面壁纸层 | 纯 KWin 模式按需常驻 | 提交后 `<= 3.0 MiB`（不含 SHM） | 无冲突 |
| **`KoraAI`** | `kora-ai` | `kora-ai` | **`kai`** | 桌面原生 AI 对话助手（可选） | 常驻（0 SHM）+ 懒启网络线程 | 空闲 `<= 4.5 MiB`（对话 `<= 18 MiB`） | 无冲突 |
| **`KoraCtl`** | `kora-suite` | **`kora`** | **`kctl`** | 系统集成与切换入口 | 纯 CLI / Multicall 入口 | `0 MiB` | 直接 `kora kde switch` 更顺手 |

> \[!TIP\] **轻量无状态守护进程可选“三合一”（`kora-daemon`）** `KoraBar`、`KoraShell`、`KoraLock`、`KoraPolkit`、`KoraAI` 始终保持独立进程隔离（防崩溃波及或安全边界隔离）；而 **`KoraNotify` + `KoraOSD` + `KoraClip`** 均属极轻无重状态辅助服务，支持通过统一进程 **`kora-daemon`** 合并运行，共享唯一一条 Wayland 连接、唯一一条 `zbus` 会话总线连接与同一块 `256 KiB` 字形 Slab，再省 **`6–8 MiB`** 私有内存与 2 个后台进程。

---

## 2. 现代 Wayland 桌面兼容矩阵

| Wayland 合成器 / 桌面环境 | 优先级 | `KoraBar` & 桌面外壳套件支持度 | `KoraShell` (`kshell`) 支持度 | 核心绑定协议 |
| :--- | :--- | :--- | :--- | :--- |
| **KDE Plasma 6（KWin Wayland）** | **Tier 1（主力）** | **完整原生支持**（支持渐进共存与彻底去 `plasmashell` 化 + UUID 窗口控制 + 三岛精准毛玻璃 + 最小化飞入按钮） | **完整原生支持**（含 KWin 原生磨砂与 Quake 下拉） | `zwlr_layer_shell_v1`、`org_kde_plasma_window_management`（`.desktop` 授权）、`org_kde_plasma_virtual_desktop_management`、`org_kde_kwin_blur_manager`、`ext_session_lock_v1`、`ext_data_control_v1` |
| **Hyprland / Sway** | **Tier 1（CI 验证）** | **完整原生支持**（含 SNI Watcher 自动宿主抢注与模糊规则生成） | **完整原生支持** | `zwlr_layer_shell_v1`、`zwlr_foreign_toplevel_management_v1`、`ext_workspace_manager_v1`、`xdg_activation_v1`、`ext_image_copy_capture_v1` / `zwlr_screencopy_manager_v1` |
| **Labwc / Niri / COSMIC / Wayfire / River** | **Tier 2（标准兼容）** | **完整原生支持** | **完整原生支持** | `zwlr_layer_shell_v1`、`zwlr_foreign_toplevel_management_v1` / `ext_foreign_toplevel_list_v1`、`ext_workspace_manager_v1` |
| **GNOME（Mutter）** | 仅终端 | 不适用（Mutter 未开放 `wlr-layer-shell`） | **完整原生支持**（独立替代 GNOME Terminal；Quake 自动回退为无边框置顶 `xdg_toplevel`） | `xdg_shell`、`wp_fractional_scale_v1`、`zwp_text_input_v3`、`wl_data_device`、`zwp_primary_selection_v1`、`wp_cursor_shape_v1` |

> \[!NOTE\] `kora doctor` 启动时会自动探测合成器公开的 Wayland Global 协议与 KDE `.desktop` 特权授权状态：若检测到不支持 `zwlr_layer_shell_v1` 的合成器（如 GNOME Mutter），会给出清晰提示；而 **`KoraShell` 在包括 GNOME 在内的全部 Wayland 桌面上均可独立全功能运行**。

---

## 3. 单仓库 Monorepo 工程拓扑与统一 IPC 总线

### 3.1 Cargo Workspace 目录结构

```text
kora/  (https://github.com/AyanamiRay/kora.git)
├── Cargo.toml                 # Workspace 根配置 + 统一 Cargo.lock 依赖锁定 + PGO/LTO Profile
├── crates/                    # 共享底层库 (kora-kit)
│   ├── kora-sys/              # <150 行 OS 原语隔离层 (#![deny(unsafe_code)] + 局部 #[expect])：mmap、mlock+MADV_DONTDUMP、madvise、malloc_trim、RLIMIT_CORE=0、memfd F_SEAL_*、PTY setsid+TIOCSCTTY
│   ├── kora-wl/               # #![forbid(unsafe_code)]：calloop + sctk 封装：layer-shell、wp_fractional_scale_v1、wp_cursor_shape_v1、wp_single_pixel_buffer_v1、wp_alpha_modifier_v1、KWin Blur、xdg_activation_v1、text-input-v3
│   ├── kora-draw/             # #![forbid(unsafe_code)]：预乘 ARGB8888 整数直刷、256B 同心圆角超采样模板、Gamma-1.8 LUT、swash 256KB 固定字形 Slab + TTC face_index mmap、整数物理像素锁格、内置统一矢量 UI 图标子集（1.75px 线宽）
│   ├── kora-input/            # #![forbid(unsafe_code)]：全家族统一纯 Wayland 文本输入控件（zwp_text_input_v3 fcitx5 候选框坐标同步、光标/选区/撤销/密码掩码、Ctrl+W/U 及全局导航键位）
│   ├── kora-theme/            # #![forbid(unsafe_code)]：6 套旗舰主题、Portal 深浅色监听、KDE KPackage 壁纸 OKLCH (>=4.5:1) 取色、零分配 en/zh 静态词典、GTK4/Qt 配色桥接生成器
│   ├── kora-vault/            # #![forbid(unsafe_code)]：统一 Secret Service + Argon2id/XChaCha20-Poly1305 加密库（mlock+MADV_DONTDUMP 锁页，供 KoraShell/KoraAI/KoraClip 复用，锁屏一键全清零）
│   ├── kora-redact/           # #![forbid(unsafe_code)]：基于 regex-lite 的零回溯统一脱敏引擎（Token/Bearer/AWS Key/密码/生产 IP，供 KoraShell 日志、KoraAI 云端发前与 KoraClip 复用）
│   ├── kora-ipc/              # #![forbid(unsafe_code)]：$XDG_RUNTIME_DIR/kora/ (0700) 按 $WAYLAND_DISPLAY 隔离的 SO_PEERCRED + /proc/<pid>/exe 白名单总线
│   ├── kora-vt/               # #![forbid(unsafe_code)]：KoraShell 独立终端引擎（SIMD-ASCII + Scroll-Out 快路径 / 16B Cell / 256KB PagePool / lz4_flex / OSC7/133/9;4 / DEC2026 / Fuzz 防护）
│   └── kora-ssh/              # #![forbid(unsafe_code)]：按需懒启动单线程 russh（0 握手分屏/动态隧道/双向 SFTP/原地快改/密钥管理/主机组巡检）+ 托管私有 ControlMaster 的 OpenSSH 智能兜底
├── apps/                      # 独立业务组件 (全部 #![forbid(unsafe_code)]，仅 klk-sys 隔离 libpam)
│   ├── kora-bar/              # 桌面任务栏、工作区、控制中心胶囊与 SNI 托盘
│   ├── kora-shell/            # 单实例多窗口终端与 SSH 工作台（含 Quake 下拉）
│   ├── kora-launch/           # 全局启动器与多模命令面板（替代 KRunner）
│   ├── kora-shot/             # 纯 Wayland 物理像素对齐截图、轻量标注与贴图（替代 Spectacle）
│   ├── kora-notify/           # 通知守护进程与历史抽屉（替代 Plasma 通知；可选合入 kora-daemon）
│   ├── kora-clip/             # 防密内存剪贴板历史守护（替代 Klipper；可选合入 kora-daemon）
│   ├── kora-osd/              # 穿透式音量/亮度/状态浮层（替代 Plasma OSD；可选合入 kora-daemon）
│   ├── kora-polkit/           # 极轻量 Polkit 提权弹窗（替代 polkit-kde-agent）
│   ├── kora-lock/             # ext_session_lock_v1 防穿透锁屏 + logind 抑制锁（替代 kscreenlocker）
│   ├── kora-wall/             # 纯 KWin 模式专属 KPackage 壁纸渲染层
│   ├── kora-ai/               # 桌面原生 AI 对话助手（可选，侧边抽屉 + 多模态截屏/终端排错联动）
│   └── kora-ctl/              # 统一 CLI (`kora`)、KDE 模式切换、kora-daemon 与可选 Multicall 入口
├── packaging/
│   ├── debian/                # 分包规则 (kora-bar / kora-shell / kora-ai / kora-suite) + 合规 .desktop 文件
│   └── systemd/               # kora-desktop.target 与带沙箱加固的 systemd --user service 模板
├── scripts/                   # build-deb.sh (amd64/arm64 原生 PGO), verify-wayland.sh (Headless 门禁)
└── README.md                  # 纯英文主文档
```

### 3.2 统一本地 IPC 总线拓扑

```mermaid
flowchart TB
    subgraph KWin["合成器层：KDE KWin Wayland（或 Hyprland / Sway / Niri）"]
        WL["Wayland Protocols: layer-shell / kwin-blur / ext-session-lock / ext-data-control / xdg-activation"]
    end

    subgraph Bus["统一本地 IPC 总线 ($XDG_RUNTIME_DIR/kora/kora-bus-$WAYLAND_DISPLAY.sock, 0700 + SO_PEERCRED + exe 白名单)"]
        HUB["版本化白名单事件广播与点对点路由（主题/语言/电源状态 · 投屏防社死 · 锁屏/提权防截屏 · Vault 清零 · 告警直达 · AI 上下文）"]
    end

    subgraph Daemons["常驻极轻守护层 (隐藏时 0 SHM · 空闲/息屏 0 Hz)"]
        BAR["KoraBar (kbar)\n面板 / 控制中心"]
        LAUNCH["KoraLaunch (klaunch)\n启动器 / 命令面板"]
        DAEMON["kora-daemon (可选三合一)\nKoraNotify + KoraOSD + KoraClip"]
        POLKIT["KoraPolkit (kpolkit)\n提权鉴权弹窗"]
        WALL["KoraWall (kwall)\n纯 KWin 壁纸层"]
        AI["KoraAI (kai)\n原生 AI 助手 (可选)"]
    end

    subgraph OnDemand["按需/交互应用层"]
        SH["KoraShell (kshell)\n终端 & SSH 工作台"]
        SHOT["KoraShot (kshot)\n截图 & 贴图工具"]
        LOCK["KoraLock (klk)\n原生防穿透锁屏"]
    end

    WL <--> Daemons
    WL <--> OnDemand
    Daemons <--> HUB
    OnDemand <--> HUB
```

---

## 4. `KoraBar` (`kbar`) 核心桌面能力与双合成器协议协商

### 4.1 职责聚焦与主力桌面模块体系

在全家桶架构下，全局启动器、通知守护、剪贴板历史已解耦为 `KoraLaunch`、`KoraNotify`、`KoraClip` 独立微服务（`KoraBar` 通过 IPC 无缝联动；若用户仅单独安装 `kora-bar`，仍保留极简内建兜底能力）。`KoraBar` 聚焦于顶栏与控制中心：

* **窗口列表、固定应用与工作区切换**：支持常用应用固定（`kbar pin`）、鼠标拖拽排序、左键聚焦/最小化、中键关闭、右键窗口菜单；工作区胶囊支持滚轮切换与活跃指示滑行过渡。
* **快捷系统控制中心胶囊（全事件/按需驱动，0 后台轮询）**：
  * **音频、屏幕亮度与无线外设电量**：胶囊上直接滚轮（消费 `axis_value120`）无级调节 PipeWire 音量与 `backlight` 亮度，中键一键静音，左键切换输出 Sink；电池/蓝牙面板通过 `UPower` + `BlueZ` 信号驱动展示**蓝牙耳机、无线键鼠剩余电量**（`< 15%` 琥珀色预警）及常用音频设备一键重连；
  * **网络与系统监控**：实时网速/SSID/IPv4 弹窗；CPU/内存折线图（Sparkline）弹窗（**遍历 `/proc/[0-9]*` 的 Top 5 进程采样严格仅在弹窗打开期间运行**，关弹窗即 0 开销）；
  * **电源性能档位、防息屏“咖啡因”与屏幕拾色器**：对接 `power-profiles-daemon` / `tuned-ppd` 一键切 `Power Saver / Balanced / Performance`，并作为**全家族唯一 `UPower` 监听者经 IPC 广播交流电/电池状态**；通过 Wayland 原生 **`zwp_idle_inhibit_manager_v1`** 一键点亮 `☕` 防锁屏休眠；内置滴管按钮按需调用标准 **`org.freedesktop.portal.Screenshot::PickColor`** 取色并自动写入 `#RRGGBB` / `oklch(...)` 至剪贴板（0 常驻内存）。
* **场景感知动态胶囊与效率微工具**：
  * **输入法中英状态 & `CapsLock` 防呆微胶囊**：监听 `wl_keyboard::modifiers` `CapsLock` 锁存与 Fcitx5 D-Bus 状态，常态英文小写自动隐藏（0 占地），开启 `CAPS` 或切中文（`中`）时立即浮现提示；
  * **Wayland 投屏/录音隐私圆点 & MPRIS2 迷你媒体胶囊**：感知 PipeWire Screencast / 麦克风活跃流亮起琥珀/绯红隐私点（并经 IPC 联动 `KoraNotify` 开启 DND、`KoraShell` 隐藏公网 IP、`KoraAI` 自动收起侧边栏）；监听 `org.mpris.MediaPlayer2` 播放时浮现曲名与切歌，停止播放 0 宽度隐藏；
  * **通知铃铛胶囊、AI 思考呼吸点、公历/农历日历、零额外定时器番茄钟、双模 SNI 托盘、SSH 快连胶囊与 `5s` 超时沙箱脚本小组件**（`widgets.toml`）。

### 4.2 双合成器协议自动协商（`CompositorAdapter`）

`kora-bar` 启动时扫描 `wl_registry` 一次性完成后端装配，零运行期分支损耗：

| 能力模块 | KDE Plasma 6（KWin）绑定协议 | wlroots / COSMIC 绑定协议 | 统一抽象行为 |
| :--- | :--- | :--- | :--- |
| **面板定位与留白** | `zwlr_layer_shell_v1` | `zwlr_layer_shell_v1` | 锚定顶/底、`exclusive_zone` 留白、稳定 namespace `"kora-bar"` |
| **窗口列表与控制** | `org_kde_plasma_window_management`（`.desktop` 授权） | 优先 `zwlr_foreign_toplevel_management_v1`，次选 `ext_foreign_toplevel_list_v1` | 屏蔽 UUID 与对象差异，统一映射至代际句柄 `ToplevelId` |
| **虚拟桌面/工作区** | `org_kde_plasma_virtual_desktop_management` | `ext_workspace_manager_v1` | 统一输出有序工作区列表与活跃态 |
| **原生毛玻璃模糊** | `org_kde_kwin_blur_manager` | 合成器规则（匹配 `"kora-bar"`） | KDE 下按三岛圆角外接矩形动态提交 `wl_region`，岛间缝隙透明不模糊 |
| **弹窗与焦点抓取** | `xdg_popup` + `xdg_positioner` / `layer_surface` | 同左 | 鼠标点击凭点击 `serial` 调 `xdg_popup::grab` 点外即关；快捷键无 `serial` 呼出走 `OnDemand` 独立 `layer_surface` |
| **跨应用聚焦激活** | `xdg_activation_v1` | `xdg_activation_v1` | 绑定输入 `serial` + `surface` 生成合法令牌发给目标应用 |

```rust
/// CompositorAdapter 内部 SlotMap 分配的轻量代际句柄
/// （屏蔽 KDE Plasma 6 的字符串 UUID `window_with_uuid` 与 wlroots 协议对象差异）
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToplevelId(pub u32);

bitflags::bitflags! {
    #[derive(Clone, Copy, Default)]
    pub struct ToplevelFlags: u8 {
        const ACTIVE     = 1 << 0;
        const MINIMIZED  = 1 << 1;
        const MAXIMIZED  = 1 << 2;
        const URGENT     = 1 << 3; // 兼容 OSC 133 命令完成呼吸光
    }
}

pub struct ToplevelEntry {
    pub id: ToplevelId,
    pub app_id: String,        // 复用 String 容量，更新时 clear() + push_str()
    pub title: String,
    pub flags: ToplevelFlags,
    pub output_id: Option<u32>,
    pub progress_pct: Option<u8>, // 联动 KoraShell OSC 9;4 实时构建/下载进度
}

pub enum ToplevelCmd {
    Activate(ToplevelId),
    ToggleMinimize(ToplevelId),
    Close(ToplevelId),
}

pub trait WindowBackend {
    fn dispatch_cmd(&mut self, cmd: ToplevelCmd);
    /// KDE 专属：同步任务栏按钮坐标给 KWin，最小化窗口动画精准飞入对应按钮
    fn sync_minimized_geometry(&mut self, _id: ToplevelId, _surface: &WlSurface, _rect: Rect) {}
}
```

### 4.3 KWin 特权授权、SNI 抢注与共享图标图集

1. **KWin 特权接口 `.desktop` 真实路径授权与协议版本钳制**：`.deb` 内置 `/usr/share/applications/kora-bar.desktop` 必须写明真实二进制路径 `Exec=/usr/bin/kora-bar`（而非软链 `kbar`），并声明 `X-KDE-Wayland-Interfaces=org_kde_plasma_window_management`；绑定协议严格按 `min(server_version, MAX_SUPPORTED_VERSION)` 向下协商版本。
2. **SNI 托盘双角色（自动抢注 `StatusNotifierWatcher`）**：KDE 渐进模式下对接 `kded6`；在 **Pure KWin（屏蔽 `plasmashell`）或 Hyprland / Sway** 下，若检测到 D-Bus 无主，自动抢注 `org.kde.StatusNotifierWatcher`，确保 Fcitx5、Clash、Telegram 等托盘 100% 正常挂载。
3. **跨进程只读 `mmap` 图标图集（原子替换防 `SIGBUS`）& IPC 总线宿主归属**：
   * 预光栅化的 `.desktop` SVG/PNG 缩略图打包为单文件 `$XDG_CACHE_HOME/kora/icons.atlas` 供各进程 `mmap(PROT_READ)` 共享；更新时严禁原地 `O_TRUNC` 覆写，必须写入 `icons.atlas.tmp.<pid>` → `fsync` → 原子 `rename(2)` 替换并经 IPC 广播 `AtlasUpdated` 通知重映射；
   * `kora-bus-$WAYLAND_DISPLAY.sock` 由 `kora-daemon` 托管纯内存 Pub/Sub 路由（未装 `kora-daemon` 时由 `KoraBar` 自动兜底监听；单装 `KoraShell` 时直连自有 Socket），所有客户端支持指数退避断线重连并自动重同步全局状态快照；隐藏面板时保留 `2px` 透明边缘 `layer_surface` 零轮询监听 `wl_pointer::enter`。

---

## 5. `KoraShell` (`kshell`) 核心终端架构与远程 SSH 工作台

### 5.1 核心终端体验

| 核心维度 | `KoraShell` (`kshell`) 的纯 Wayland 原生实现 |
| :--- | :--- |
| **Core / UI 彻底解耦** | 拆分为无 UI 依赖的 `crates/kora-vt`（VT100/xterm/OSC/SGR 状态机 + `256 KiB` `PagePool`）与 `apps/kora-shell`（纯 Wayland 渲染层），可独立 Fuzz 与基准测试 |
| **单实例守护多窗口** | 默认通过 `$XDG_RUNTIME_DIR/kora/korashell-$WAYLAND_DISPLAY.sock` 由单进程管理多个 `xdg_toplevel` 窗口（保留 `--standalone`），跨窗口共享字体 `mmap`、字形缓存、已解锁 `kora-vault` 与 SSH 连接池，多开每窗仅增 `~4–6 MiB` |
| **多路解耦与零撕裂渲染** | 独立 PTY 读写线程 + Wayland 渲染主线程 + 按需懒启动 SSH 单线程运行时；预乘 ARGB8888 整数直刷 + 矢量框线/8 点盲文 + `damage_buffer` + `wl_surface.frame` 原生 VSync + `DECSET 2026` 同步帧 |
| **现代输入、分屏与快终端** | 32px 一体化 CSD 标签栏、扁平句柄分屏树（支持跨窗拖标签与 SSH 同连接 0 握手分屏）、`zwp_text_input_v3` 中文输入法、`CLIPBOARD`+`PRIMARY` 双剪贴板、二/三/四击语义划选、Vi 复制、Quick Hints、Quake 下拉终端 |
| **安全无污染 Shell Integration 与命令块时间旅行** | 本地自动注入 Bash/Zsh/Fish 钩子；**远端 `auto` 严格仅做被动 `OSC 7`/`OSC 133`/`OSC 9;4` 解析（严禁向远端 `stdin` 盲敲命令）**，配 `kshell host install-integration` 显式安装器；支持**选中任意两个历史命令块一键内联高亮 Diff**，以及 **`Ctrl+Shift+O` 命令大纲与一键秒跳上一条报错命令**（支持一键“AI 诊断”） |
| **会话恢复与防崩热重载** | `sessions.toml` 仅保存窗口/分屏拓扑、本地目录与主机 `id`（绝不落盘屏幕敏感输出）；配置写错语法时保留旧配置并在顶部展示精确到行号的非阻塞报错横幅 |

### 5.2 结构化主机资产库与零明文凭证安全

```toml
# ~/.config/kora/hosts.toml（零明文密码，可安全纳入 Git Dotfiles 同步）
[[host]]
id = "prod-web-01"
name = "Prod East Web 01"
group = "Production"
tags = ["prod", "nginx", "cn-east"]
color = "danger"                  # 2px crimson top bar + PROD badge + Prod guardrails
address = "10.20.30.40"
port = 22
user = "ops"
auth = "key"                      # key | agent | vault_password
identity_file = "~/.ssh/id_ed25519_prod"
jump_host = "bastion-hz"          # Automatic ProxyJump chain
forward_agent = false             # Default OFF; explicit per-host opt-in only
shell_integration = "auto"        # auto (passive OSC parse only) | off
forwards = ["L:8080:127.0.0.1:80", "D:1080"]
startup_cmd = "tmux new -A -s main"
keepalive_secs = 20
auto_reconnect = true
```

* **优先密钥 / `ssh-agent` / FIDO2 + 密钥全生命周期管理**：复用系统 `ssh-agent` 与 `~/.ssh/id_*`，支持 `kshell host import-ssh` 导入 `~/.ssh/config`、`kshell key gen` 生成 `Ed25519`/`Ed25519-SK`、首次密码登录后底栏一键 `Install SSH Key`（原生内存级 `ssh-copy-id`），以及 OpenSSH CA 证书过期预警。
* **统一密码双后端托管（`kora-vault`）**：优先对接 Linux 桌面 Secret Service（KWallet / GNOME Keyring / KeePassXC）；兜底本地 **Argon2id + XChaCha20-Poly1305** 加密库（`~/.local/share/kora/vault.enc`，`0600`），4 KiB 主密钥专页施加 **`mlock` + `MADV_DONTDUMP`**，超时或收到 `KoraLock` 锁屏广播立即 `zeroize` 清零上锁。

### 5.3 智能双模 SSH 引擎、双向 0 握手 SFTP 与运维工具箱

* **默认主引擎（按需懒启动 `russh` 单线程 `tokio(current_thread)`）**：纯本地终端 0 异步线程；单线程承载 50+ SSH 连接（每连接 `~400–600 KiB`），全部断开空闲 60s 自动销毁运行时；支持**同连接 0 握手极速分屏**、**动态增删隧道 + 端口冲突预检 + 远端监听端口自动感知（Auto Port-Forward Hint）**。
* **双向 0 握手 SFTP 与本地 `$EDITOR` 原地快改（`kshell edit`）**：
  * 拖入上传前经 SFTP `realpath` + `lstat` 解析 `OSC 7` 物理路径防软链劫持；支持选中远端路径一键 0 握手下载；
  * `Quick Edit` 将远端文件拉取至 `$XDG_RUNTIME_DIR/kora/edit/`（`0600` 内存 `tmpfs`）唤起本机编辑器，保存时 `inotify` 原子写回远端，关闭即粉碎本地副本；限制 SFTP 在途窗口（`256–512 KiB`）保障交互敲字 `< 1ms`。
* **托管私有 `ControlMaster` 的 OpenSSH 智能兜底**：检测到 `ProxyCommand`、FIDO2、Kerberos 或老旧算法时自动切走 `/usr/bin/ssh` + 私有复用套接字 `$XDG_RUNTIME_DIR/kora/ssh-mux-%C`，保持同等的 0 握手分屏、动态隧道与 SFTP 体验。
* **生产运维工具箱**：多窗格广播输入（`Ctrl+Shift+B`，默认排除 `danger` 生产窗格）、窗格只读锁（`Ctrl+Shift+L`）、断网清缓冲重连、参数化命令片段库（`snippets.toml`）、主机组并发巡检（`kshell exec --tag`）、后台盯屏哨兵（Output & Stall Watcher）、流式日志落盘（`.log` / `.cast`）与基于 `kora-redact` 的脱敏导出。

---

## 6. 全家桶扩展组件设计（彻底替换 KDE 冗余外壳 + 原生 AI 融合）

### 6.1 第一梯队：高频交互组件

#### `KoraLaunch`（`klaunch` —— 替代 KRunner & 应用启动器）

* **协议与输入法**：`zwlr_layer_shell_v1`（`Overlay` 层、`Exclusive` 键盘独占）+ KWin 圆角模糊；复用 **`kora-input`** 完整接入 `zwp_text_input_v3`（维护 `set_cursor_rectangle`），根治 `fcitx5` 候选框错位；凭回车 `serial` 签发 `xdg_activation_v1` 令牌。
* **多模命令前缀（`nucleo` 毫秒级模糊搜索 + 中文拼音首字母）**：默认 `.desktop` 应用启动（共享 `mmap` `icons.atlas`）、`@` 直连 `KoraShell` 主机库、`:` 直搜 `KoraClip` 剪贴板历史、`/` 跨工作区窗口切换、`=` 内建科学计算与进制换算、`?` 极速向 `KoraAI` 提问并支持一键展开侧边栏、`>` 系统电源与性能档位动作。
* **0 SHM 驻留**：`klaunch --daemon` 隐藏时销毁 `wl_buffer`，驻留 `VmRSS <= 4.5 MiB`，按键呼出 `< 8ms`。

#### `KoraShot`（`kshot` —— 替代 Spectacle）

* **双路无损截屏后端**：KDE Plasma 6 **首选经 `kora-shot.desktop` 授权的 `org.kde.KWin.ScreenShot2`**（按 `Print` 零 Portal 弹窗直入选区），`org.freedesktop.portal.Screenshot` 作为无授权兜底；wlroots 走 `ext_image_copy_capture_v1` / `zwlr_screencopy_manager_v1`。
* **分数缩放物理像素 1:1 对齐、窗口吸附与延迟截图**：抓取原生物理像素帧缓冲并经 `wp_viewporter` + `wp_fractional_scale_v1` 精确映射，根治 `150%/175%` 偏移发虚；支持悬停窗口智能吸附框选与 `3s`/`5s` 延迟截图（抓取右键菜单与 Tooltip）。
* **轻量标注、贴图、AI 识图与防截屏联动**：矩形/箭头/高亮/马赛克打码/文字；`Ctrl+P` 选区变为置顶贴图窗；按 **`A` 键**经 `memfd` 零磁盘中转喂给 `KoraAI`；`KoraPolkit` 或 `KoraLock` 活跃时自动拒绝截屏；移交 `KoraClip` 保活前先压缩为 `image/png`（避免 4K 原始 RGBA 撑爆 `8 MiB` 上限），自身进程立即退出（`0 MiB` 残留）。

#### `KoraNotify`（`kntf` —— 替代 Plasma 通知中心）

* **协议与接管**：纯 Rust `zbus`（零 `tokio`）实现 `org.freedesktop.Notifications` v1.2（含 `actions`、`urgency`、`image-data`、`replaces_id`），严格过滤 HTML 富文本子集；支持独立运行或合入 `kora-daemon`。
* **联动与零闲置**：独立 `layer_surface` 气泡 + KWin 模糊；悬停暂停倒计时、左键聚焦、中/右键消除；维护最近 50 条纯内存历史与 `KoraBar` 铃铛胶囊联动；无活跃气泡时销毁 `wl_buffer`（空闲 `<= 4.0 MiB`、`0 Hz`）。

### 6.2 第二梯队：系统闭环微型组件

| 组件 | 核心协议 / 机制 | 关键特性与安全设计 |
| :--- | :--- | :--- |
| **`KoraClip`** (`kclip`) | `ext_data_control_v1` / `zwlr_data_control_manager_v1` | 纯内存环形存储（50 文本 + 10 缩略图，硬上限 `<= 8 MiB`，注销即焚）；自动跳过 `x-kde-passwordManagerHint=secret` 密码管理器条目并复用 `kora-redact` 识别敏感内容；兼任 `KoraShot` 剪贴板保活宿主；可选合入 `kora-daemon` |
| **`KoraOSD`** (`kosd`) | `zwlr_layer_shell_v1`（空 `wl_input_region` 鼠标穿透）+ `wp_alpha_modifier_v1` | 监听 PipeWire、`backlight` `udev`、`power-profiles-daemon`、`CapsLock`；支持 `kosd volume +5%` 快捷键直调；淡出即销毁 `wl_buffer`（空闲 `<= 3.0 MiB`）；可选合入 `kora-daemon` |
| **`KoraPolkit`** (`kpolkit`) | `zbus` 注册 `org.freedesktop.PolicyKit1.AuthenticationAgent` + 调用 `/usr/lib/polkit-1/polkit-agent-helper-1` | 全屏 `wp_single_pixel_buffer_v1` 暗色压暗 + `Exclusive` 键盘防伪造 + `kora-input` 密码掩码；弹窗期间经 IPC 通知 `KoraShot`/`KoraAI` 禁止截屏与读剪贴板；密码缓冲驻留 `mlock + MADV_DONTDUMP` 页，用完即 `zeroize` |
| **`KoraLock`** (`klk`) | `ext_session_lock_v1` + `ext_idle_notify_v1` + `logind` `sleep` 延迟抑制锁 + `Session::Unlock` + `fprintd` | 收到 `PrepareForSleep(true)` 后先等待合成器 `locked` 再放行休眠防闪桌面；设 `OOMScoreAdjust=-900` 并将 PAM/`fprintd` 隔离于独立工作线程防崩溃触发红屏锁死；监听 `logind` `Unlock` 支持 `loginctl unlock-session` 逃生解锁；动态响应锁屏期 `wl_output` 热插拔；广播触发 `kora-vault` 全清零与 `KoraBar` 停 `timerfd` |
| **`KoraWall`** (`kwall`) | `zwlr_layer_shell_v1`（`Background` 层）+ `wp_viewporter` | 仅在 Pure KWin 模式启用；原生解析 KDE KPackage 壁纸目录（自动适配 Portal 深浅色 `images/` 与 `images_dark/`），提交后释放解码堆并推送路径给 `KoraBar` 触发 OKLCH 取色，运行期 `0 Hz` |

### 6.3 原生 AI 桌面融合组件：`KoraAI`（`kai` · 独立可选）

* **双态零打扰交互与流式帧合并**：
  * **侧边抽屉（默认 `Meta+A`）**：通过 `zwlr_layer_shell_v1` 锚定屏幕右侧（`Overlay` 层 + KWin 毛玻璃），不挤占现有窗口布局；配合 `KoraLaunch` 的 `?` 模式实现极速单次问答并一键展开深聊；
  * 复用 `kora-input`（`fcitx5` 适配）与 `kora-draw`；SSE 流式吐字严格绑定 **`wl_surface.frame` 按屏幕刷新率批量合帧**，杜绝逐 Token 重绘耗电；内建轻量 Markdown 渲染，代码块自带 **`Copy`** 与 **`Send to KoraShell`** 按钮。
* **全家桶原生 IPC 上下文联动**：
  * **联动 `KoraShell`**：一键拉取 `OSC 133` 最后一条报错命令与输出进行排错；AI 生成的修复命令可一键填入当前窗格输入框（**严禁自动回车**）；
  * **联动 `KoraShot`**：截屏按 `A` 键经 `memfd` 零磁盘中转喂给多模态视觉模型（报错弹窗识别、图表翻译、公式转 LaTeX）；
  * **联动 `KoraClip`**：读取最新剪贴板/`PRIMARY` 选区一键执行预设 Prompt（翻译、代码解释、润色）；
  * **联动 `KoraBar`、`KoraPolkit` & `KoraLock`**：长思考时顶栏亮起微呼吸点；投屏防社死（Screencast Active）自动收起侧边栏；提权/锁屏期间禁止读取屏幕与剪贴板，锁屏时清空内存“无痕对话”与已解密 API Key。
* **双轨模型后端与懒启动预算**：
  * 统一支持 **OpenAI-Compatible SSE**（覆盖 DeepSeek、OpenAI 及本地 **Ollama / `llama.cpp` / vLLM**）+ 原生 Gemini / Anthropic 适配器；支持按场景自动路由（简单翻译/剪贴板优先走本地 `127.0.0.1`）；
  * 隐藏时销毁 `wl_buffer`（0 SHM），不常驻重型网络运行时，**空闲 `VmRSS <= 4.5 MiB`、`0 Hz` CPU**；活跃流式对话期 `<= 18 MiB`，空闲 60s 回收网络缓冲。
* **AI 专属隐私与安全红线**：
  * **云端发送前强制脱敏（`kora-redact`）与发前审查预览**：目标非 `127.0.0.1`/局域网模型时自动脱敏，并在输入框上方展示可点击审查/删除的附件胶囊（如 `📎 cargo error · 28 lines · 2 secrets redacted`）；支持 `Esc` 立即中断流式生成关闭连接，以及断网时自动降级本地 Ollama；
  * **Human-in-the-Loop**：严禁静默执行任何命令或系统写操作；向 `KoraShell` `danger` 生产窗格下发命令触发二次红牌确认；
  * **凭证与历史**：API Key 强制托管于 `kora-vault`，支持纯内存“无痕模式（Incognito）”，常规历史落盘 `~/.local/share/kora/ai_history.jsonl` 并支持 `nucleo` 模糊检索。

---

## 7. KDE Plasma 6 彻底替换方案（双模式一键可逆切换）

通过 **`kora kde`** 提供两种可随时无损切换的部署模式：

| 维度 | 模式 A：渐进共存（`progressive`） | 模式 B：彻底去 `plasmashell` 化（`pure-kwin`） |
| :--- | :--- | :--- |
| **适用阶段** | 日常平滑过渡 / 开发调试期 | 全家桶就绪后的终极轻量主力形态 |
| **`plasmashell` 状态** | 保留（仅兜底桌面壁纸），通过 `evaluateScript` 无损隐藏默认面板 | **彻底屏蔽（`systemctl --user mask plasma-plasmashell.service`）** |
| **被替换/屏蔽的 KDE 组件** | 面板、`krunner`、`spectacle`、`polkit-kde`、`klipper`、Plasma OSD、通知（靠启动顺序抢占） | **上述全部 + `plasmashell` 整体 + `kscreenlocker`**，由 `KoraWall` + `KoraLock` 补齐最后两块拼图 |
| **保留的 KDE 核心底座** | `kwin_wayland`、`xdg-desktop-portal-kde`、`powerdevil`、`kded6` | **`kwin_wayland`、`xdg-desktop-portal-kde`（原生文件选择器/截图 Portal）、`powerdevil`（可选）** |
| **桌面外壳常驻内存（不含 KWin）** | `~180–260 MiB` | **`<= 32.5 MiB`（独立包） / `~18–20 MiB`（Multicall + `kora-daemon` PSS），降幅 > 93%** |

### 纯 KWin 模式（`pure-kwin`）的 `systemd --user` 编排与沙箱加固

1. **屏蔽冗余 Plasma 服务（完全可逆）**：

   ```bash
   systemctl --user mask \
     plasma-plasmashell.service \
     plasma-krunner.service \
     plasma-polkit-agent.service \
     plasma-gmenudbusmenuproxy.service
   ```
2. **关闭 KWin 内置锁屏抢占**：通过 `kwriteconfig6` 设置 `~/.config/kscreenlockerrc` 的 `Autolock=false`、`LockOnResume=false`，将 `Meta+L` 绑定 `klk`、`Alt+Space` 绑定 `klaunch toggle`、`Print` 绑定 `kshot`、`Meta+A` 绑定 `kai toggle`。
3. **挂载统一 `kora-desktop.target`、分级沙箱与 Pure KWin 补位闭环**：
   * **分级 `systemd --user` 沙箱（严禁一刀切破坏 SUID 与子应用 JIT）**：
     * 常规只读/无提权守护（`kora-daemon`、`kora-wall`、`kora-ai`）启用 `NoNewPrivileges=yes`、`PrivateTmp=yes`、`ProtectSystem=strict`、`MemoryDenyWriteExecute=yes`，无需联网的组件额外加 **`RestrictAddressFamilies=AF_UNIX`**；
     * **`kora-polkit.service` 与 `kora-lock`/`kora-idle.service` 必须豁免 `NoNewPrivileges=yes`**（确保 `setuid root` 的 `polkit-agent-helper-1` 与 `/sbin/unix_chkpwd` 正常校验密码，绝不锁死桌面），且 `kora-lock` 配置 `OOMScoreAdjust=-900`；
     * **启动器应用作用域解耦**：`KoraLaunch` 与 `KoraBar` 拉起第三方应用时统一通过 D-Bus `org.freedesktop.systemd1.Manager::StartTransientUnit`（或 `systemd-run --user --scope --slice=app.slice`）启动独立 Scope，彻底避免子进程继承 `MDWE`/`NoNewPrivileges` 导致浏览器 JIT 崩溃或 `sudo` 失效。
   * **Pure KWin 缺失系统微能力补位**：`KoraLaunch`/`KoraOSD` 承接统一会话电源菜单（`kora session` / `Meta+Shift+Q`）与外接显示器布局快切（`Meta+P` Display Switcher）；`KoraBar`/`KoraNotify` 监听 `org.freedesktop.UDisks2` 提供 U 盘热插拔打开与安全弹出通知。

   ```ini
   # ~/.config/systemd/user/kora-desktop.target
   [Unit]
   Description=Kora Pure Wayland Desktop Suite
   PartOf=graphical-session.target
   After=plasma-kwin_wayland.service
   Wants=kora-wall.service kora-bar.service kora-daemon.service kora-polkit.service kora-launch.service kora-idle.service
   
   [Install]
   WantedBy=plasma-workspace-wayland.target
   ```
4. **一键切换与 10 秒回滚**：
   * `kora kde switch --mode progressive`：启用渐进替换；
   * `kora kde switch --mode pure-kwin`：自检全套组件就绪后屏蔽 `plasmashell` 并启用 `kora-desktop.target`；
   * `kora kde restore`：一键 `unmask` 全部 Plasma 服务并恢复原始配置快照。

---

## 8. 自然主义性能、全场景屏幕适配与视觉美学基线

### 8.1 性能、功耗与内存账本（全家族 `0 Hz` 静止与息屏零唤醒）

* **自然优化边界**：`kora-draw` 固定 **`256 KiB` 常驻字形图集 Slab** 环形复用；`malloc_trim(0)` 仅在大块瞬时峰值后单次调用；`KoraShell` 光标 `1 Hz → 10s 无输入静止 0 Hz`；后台标签仅在 `>= 128 KiB` 且静默 60s 时触发 `lz4_flex` 归档；所有弹窗/浮层类守护隐藏后立即销毁 `wl_buffer`（0 SHM）。
* **全局电源联动与息屏彻底 `0` 唤醒**：`KoraBar` 单一监听 `UPower` 并广播电池模式，**切电池自动关闭 KWin 毛玻璃并强制开启 `reduce_motion`**；收到锁屏或息屏（DPMS Off）信号时**彻底暂停 `KoraBar` 的 1s `timerfd` 与 `/proc` 采样**，息屏期间绝对 `0` 次 CPU 唤醒。
* **纯 KWin + Kora Suite vs. 原生 KDE Plasma 6 内存对比（不含 KWin 本体）**：

| 桌面外壳模块 | 原生 KDE Plasma 6（约估 RSS） | Kora Suite 独立二进制（RSS 上限） | Kora Suite（`kora-daemon` + Multicall PSS） |
| :--- | :--- | :--- | :--- |
| 面板 + 壁纸 + 通知 + OSD + 剪贴板 | `plasmashell` `~280–450 MiB` | `kbar`(8.5) + `kwall`(3) + `kntf`(4) + `kosd`(3) + `kclip`(3.5) = `22.0 MiB` | `~11–13 MiB` |
| 全局启动器 | `krunner` `~65–110 MiB` | `klaunch` `<= 4.5 MiB` | `~2.5 MiB` |
| Polkit 鉴权代理 | `polkit-kde` `~35–50 MiB` | `kpolkit` `<= 3.5 MiB` | `~1.8 MiB` |
| 锁屏监听 | `kscreenlocker` 按需 + `kded6` | `klk --idle-daemon` `<= 2.5 MiB` | `~1.2 MiB` |
| 截图工具 | `spectacle` 按需 `~80–120 MiB` | `kshot` 按需（空闲 `0 MiB`） | `0 MiB` |
| 终端（首窗） | `konsole` `~75–110 MiB` | `kshell` `<= 16.0 MiB`（多开每窗 `+4–6 MiB`） | `~13–15 MiB` |
| **基础桌面外壳合计（不含终端）** | **`~380–610 MiB`** | **`<= 32.5 MiB`（降幅 > 90%）** | **`~17–19 MiB`（降幅 > 95%）** |
| **可选 AI 助手（`KoraAI` 空闲态）** | Electron/网页版 `~300–600 MiB` | `kai` `<= 4.5 MiB`（对话期 `<= 18 MiB`） | `~2.5 MiB` |

### 8.2 全场景屏幕适配与 Kora Presence 视觉美学（最后一公里统一）

* **整数物理像素锁格（Cell Pitch Snapping）**：消费 `wp_fractional_scale_v1` 将单个 `Cell` 宽高一次性锁定为整数物理像素，余数由四周 `padding` 吸收，彻底消除 `125%/150%/175%` 缩放下的背景竖向亮缝与框线不均。
* **多屏、带鱼屏、投屏与 OLED 护眼**：小屏/竖屏自动折叠断点、带鱼屏 `max_width` 居中限宽、`xdg_positioner` 防溢出；多屏窗口过滤与 `tray.primary_only = true`；Quake 终端焦点屏跟随；一键投屏演示模式（`Ctrl+Shift+M`）联动四防（红点 + 自动 DND + 隐藏公网 IP + 收起 `KoraAI`）；刘海避让与 `ui.oled_care`。
* **统一 Design Tokens、内置矢量图标与第三方应用桥接**：
  * 6 套旗舰主题（`kora-dark`、`tokyo-night`、`catppuccin`、`nord`、`debian-slate`、`kora-light`）+ Portal 深浅色 + KDE 活跃屏 KPackage 壁纸 **OKLCH 钳制取色（对比度 `>= 4.5:1`）**；
  * **内置统一矢量 UI 图标子集**：将桌面控件自身图标（音量、蓝牙、Wi-Fi、锁、搜索、AI、复制、关闭等）以紧凑路径数组（统一 `1.75px` 线宽）编入 `kora-draw`，摆脱系统图标主题割裂；
  * **第三方 GTK4 / Qt 配色非破坏性桥接**：切换主题或壁纸取色时，`kora-ctl` 生成 `~/.config/gtk-4.0/kora-accent.css` 并仅在 `gtk.css` 顶部插入带标记的 `@import "kora-accent.css"; /* kora-managed */`（绝不覆盖用户既有配置），同时备份并更新 `kdeglobals` 的 `AccentColor`，`kora kde restore` 时 100% 无损移除还原；
  * **全局统一键盘导航肌肉记忆**：全家族浮层（`KoraLaunch`、`KoraClip`、`KoraNotify`、`KoraAI`、`KoraShell` 面板）强制统一 `Esc` 退出、`Ctrl+J/K` 或方向键上下、`Tab` 切模式、`Enter` 确认。

---

## 9. 纵深安全架构、国际化与 CI 门禁

* **10 层纵深安全**：全通道智能 Paste Guard（剥离 `\x1b[201~` 与全量 BiDi）、查询反射拦截与 `OSC 52` 只写、SFTP `realpath` 防软链劫持与 `tmpfs` 即焚快改、严格 `known_hosts` + MITM 红牌阻断、`RLIMIT_CORE=0`（规避 `PR_SET_DUMPABLE=0` 保护 `/proc` 鉴权）+ `kora-vault` `mlock`/`MADV_DONTDUMP`/`zeroize` 锁页、按 `$WAYLAND_DISPLAY` 隔离的 **`SO_PEERCRED` + `readlink(/proc/<pid>/exe)` 可执行路径白名单 IPC 鉴权**、`kora-vt` 光标行回读 Prod 软护栏、`kora-redact` 流式与 AI 云端发前脱敏、提权/锁屏期间防截屏与禁读剪贴板联动、`systemd --user` 最小权限沙箱（`RestrictAddressFamilies=AF_UNIX` + `MemoryDenyWriteExecute=yes`）与 `kora doctor --fix` 权限自愈。
* **零分配国际化（`en` / `zh`）**：穷举 `const fn tr(Lang, MsgKey) -> &'static str`，默认 `en`，支持 `kora settings set language zh` 全家族瞬时热切；无论中英文界面均支持拼音首字母检索。
* **双原生 Runner PGO 与 Headless Wayland CI 门禁**：GitHub Actions 在原生 `ubuntu-24.04` (`amd64`) 与 `ubuntu-24.04-arm` (`arm64`) 上运行真实负载 PGO；默认纯 Rust `kbvm` 维持 `Depends: libc6`；门禁强制校验：
  * 常驻内存与线程数红线、高压循环回落、FD 增量 `== 0`、僵尸进程 `== 0`、静止 CPU `< 0.1%`；
  * **零隐藏 SHM 检查**：`klaunch` / `kntf` / `kosd` / `kpolkit` / `kai` 隐藏 3s 后 `/proc/<pid>/fd` 中 `memfd` 数量必须回归 `0`；
  * **锁屏竞态压测**：模拟 `ext_session_lock_v1` + `PrepareForSleep` 验证必须收到 `locked` 后才释放 `logind` 抑制锁。

---

## 10. 分阶段落地路线图（单仓 Monorepo 演进）

| 阶段 | 核心交付物 | 关键里程碑门禁 |
| :--- | :--- | :--- |
| **Phase 0：底座与 `KoraBar v0.4`** | 初始化 `kora` Monorepo 与 `kora-kit`（`kora-sys`/`wl`/`draw`/`input`/`theme`/`vault`/`redact`/`ipc`）；交付 `KoraBar`（KDE UUID 窗口管理、三岛模糊、控制中心、SNI 抢注、Display-Diff 门控、共享 `icons.atlas`） | `1080p <= 8.5 MiB`、`Threads <= 4`、FD 0 泄漏、双架构原生 PGO `.deb` |
| **Phase 1：`KoraShell v0.1`** | 交付 `kora-vt` + `kora-ssh` + `KoraShell`（单实例多窗、物理像素锁格、懒启动 `russh` + 托管 `ControlMaster`、双向 0 握手 SFTP & `kshell edit`、命令块 Diff/跳错、Quake、与 `KoraBar` 九大联动） | 首窗 `<= 16 MiB`、10 MB VT Fuzz 必过、静止 CPU `< 0.1%` |
| **Phase 2：`KoraShell v0.2` GPU** | 通过 `TermRenderer` Trait 可选启用 `wgpu`（Vulkan / DMA-BUF）GPU 后端、Kitty Graphics 内联图片协议 | 4K 全屏 0 CPU 像素缓冲 |
| **Phase 3：第一梯队替换（模式 A）** | 交付 `KoraLaunch`（`kora-input` + `@host`）、`KoraNotify`（D-Bus 接管）、`KoraShot`（分数缩放 1:1 对齐 + 标注贴图），启用 `kora kde switch --mode progressive` | 隐藏 3s 后 0 `memfd`、正式替代 `KRunner` / `Spectacle` / Plasma 通知 |
| **Phase 4：闭环与 Pure KWin（模式 B）** | 交付 `KoraClip`、`KoraOSD`、`kora-daemon`（三合一）、`KoraPolkit`、`KoraLock`、`KoraWall`、`KoraCtl`（`kora`）与 Multicall 元包 `kora-suite.deb`（含 `systemd` 沙箱与 GTK/Qt 配色桥接） | 锁屏竞态压测通过、一键 `kora kde switch --mode pure-kwin` 与 `restore` 无损回滚，外壳总内存 `<= 19 MiB`（PSS） |
| **Phase 5：原生 AI 桌面融合（`KoraAI`）** | 交付可选包 `KoraAI`（`kai`）：右侧 `layer_surface` 抽屉、SSE 帧合并渲染、双轨云端/本地模型路由、`KoraShell` 报错诊断、`KoraShot` `memfd` 多模态识图、`kora-redact` 云端发前脱敏 | 空闲 `<= 4.5 MiB` 且 0 `memfd`、脱敏与生产窗格二次确认拦截 100% 覆盖 |