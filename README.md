<p align="center">
  <img src="packaging/debian/kora.svg" width="72" height="72" alt="Kora Desktop Ecosystem" />
</p>

# Kora Desktop Ecosystem

> A pure-Wayland, native Rust desktop shell, terminal emulator, SSH/SFTP operations workbench, and privacy-first AI ecosystem built for **KDE Plasma 6 (KWin Wayland)**, **Hyprland**, and **Sway**.

[![Pure Wayland](https://img.shields.io/badge/Wayland-Pure%20Native-38bdf8?style=flat-square)](#wayland-compositor-support)
[![Zero Unsafe Business Logic](https://img.shields.io/badge/Rust-forbid(unsafe__code)-22c55e?style=flat-square)](#security--memory-architecture)
[![Debian Packaging](https://img.shields.io/badge/Packaging-Debian%20.deb%20(libc6)-818cf8?style=flat-square)](#building--debian-packaging)

---

## Highlights

- **Zero X11, Zero GTK/Qt, Zero C `libxkbcommon` / `libpam`**: Built purely on Wayland wire protocols (`wayland-client` + `calloop`, `kbvm` pure-Rust keymaps, `swash` direct alpha slab, `kora-draw` premultiplied `ARGB8888` software renderer) shipped as a **single ~2.8 MiB shared-page Multicall `.deb` (`Depends: libc6`)**.
- **Strict Memory Safety Boundary**: All 11 business crates and all 12 applications enforce `#![forbid(unsafe_code)]`. All OS-level syscalls (`mmap`, `mlock` + `MADV_DONTDUMP`, `madvise(MADV_DONTNEED)`, `malloc_trim`, sealed `memfd`, PTY `setsid`/`TIOCSCTTY`) are isolated in `< 150` LOC inside `crates/kora-sys`.
- **Natural Zero-Waste Performance**:
  - **Display-Diff `0 Hz` idle rendering** on `KoraBar` (zero redundant frames when nothing visibly changes).
  - **`0 SHM` when hidden**: `KoraLaunch`, `KoraNotify`, `KoraOSD`, `KoraPolkit`, and `KoraAI` release their `wl_shm` backing buffers immediately when dismissed.
  - **3-in-1 `kora daemon`**: Consolidates the `KoraBusHub`, `KoraNotify`, `KoraOSD`, and `KoraClip` into a single lightweight resident process.
  - **Atomic `rename(2)` `icons.atlas`**: Cross-process read-only `mmap` icon sharing without `SIGBUS` hazards.
  - **`lz4_flex` Cold Scrollback**: `16 B` `kora-vt` terminal cells with automatic scrollback compression and threshold hibernation (`>= 128 KiB` + 60s silent).
- **KDE Plasma 6 First-Class Integration**: Progressive mode (coexists safely with `plasmashell`) or Pure KWin mode (`kora kde switch --mode pure-kwin`, fully reversible via `kora kde restore`) with non-destructive GTK4/Qt accent syncing, OKLCH WCAG AA (`>= 4.5:1`) wallpaper palette extraction, and Pure KWin gap fillers (`Meta+P` Display Switcher, `Meta+Shift+Q` Session Power Menu, removable drive telemetry).
- **Built-in EN / ZH Hot-Switching**: English-first default UI/CLI with zero-allocation static EN/ZH dictionary, Chinese Lunar calendar, and offline Pinyin application search.

---

## Workspace Architecture

### Shared Libraries (`crates/`)

| Crate | Purpose |
| :--- | :--- |
| `kora-sys` | Minimal `< 150` LOC OS boundary (`ReadOnlyMmap`, `RLIMIT_CORE=0`, `mlock`/`MADV_DONTDUMP`, `MADV_DONTNEED`, `malloc_trim`, sealed `memfd`, 5s PGID sandbox shell, PTY `setsid`/`TIOCSCTTY`) |
| `klk-sys` | Crash-isolated `/sbin/unix_chkpwd` password verification wrapper for `KoraLock` (`#![forbid(unsafe_code)]`, zero `libpam`) |
| `kora-redact` | Zero-backtracking `regex-lite` secret & production IPv4 redaction engine shared by `KoraShell`, `KoraAI`, and `KoraClip` |
| `kora-vault` | Argon2id + XChaCha20-Poly1305 encrypted credential vault (`vault.enc`, `0600`, `mlock` + `Zeroize`, auto-lock) |
| `kora-theme` | XDG paths, static EN/ZH i18n, 14 WCAG-AA flagship themes (10 dark + 4 light), KDE KPackage OKLCH wallpaper extractor, non-destructive GTK4/Qt accent bridge, Pinyin, and Lunar calendar |
| `kora-ipc` | Versioned (`<= 64 KiB`) Unix domain socket pub/sub hub & client with `SO_PEERCRED` UID + `/proc/<pid>/exe` verification and reconnect state snapshots |
| `kora-input` | Unified Wayland `zwp_text_input_v3` IME preedit, password masking (`•`), undo, and keyboard navigation engine |
| `kora-draw` | Versioned TTC `face_index` SC font cache, `256 KiB` `swash` `GlyphAtlas` + Gamma-1.8 LUT + tabular digits, atomic `icons.atlas`, supersampled `16×16` concentric corners, `14px` text fade, Cell Pitch Snapping, and built-in `1.75px` vector UI glyphs |
| `kora-wl` | Live Wayland protocol capability probing, KWin/wlroots compositor adapter, `ShmBufferSlot` (with `release_on_hide`), and `kbvm` pure-Rust keymap |
| `kora-vt` | `16 B` `Cell` VT100/xterm/Kitty parser with ASCII fast-path, `lz4_flex` cold scrollback, `OSC 7` / `OSC 133` (command blocks & inline Block Diff) / `OSC 9;4` / `DECSET 2026`, write-only `OSC 52`, and `CSI 21 t` spoofing guard |
| `kora-ssh` | `hosts.toml` catalog, `~/.ssh/config` importer, managed `0700` `ControlMaster` builder, anti-symlink SFTP validation + `0600` tmpfs Quick-Edit with shred-on-drop, port conflict check + Auto Port-Forward Hint, and passive-only remote Shell Integration |

### Applications (`apps/`)

| Binary | Alias | Role |
| :--- | :--- | :--- |
| `kora-bar` | `kbar` | Pure-Wayland desktop bar (`bar` / `floating` / `islands`, empty-center collapse, ultrawide centering, notch safe-area, hardware capsules, Pomodoro, Caffeine, sandboxed `widgets.toml`) |
| `kora-shell` | `kshell` | Single-instance multi-window terminal & SSH/SFTP workbench (SlotMap splits, `TermRenderer` trait, Quake mode, Smart Paste Guard with full Trojan Source BiDi check, Prod cursor-line soft guard, Broadcast exclusion, `.cast`/`.log` redacted recording) |
| `kora-launch` | `klaunch` | Overlay fuzzy launcher (`nucleo-matcher` + Pinyin, `@` SSH, `:` Clipboard, `/` Windows, `=` Calc, `?` KoraAI, `>` Session, `systemd-run --user --scope` spawning) |
| `kora-shot` | `kshot` | Instant-exit screenshot, annotation (rect/highlight/mosaic), PNG-compressed clipboard handoff, zero-disk `memfd` -> `KoraAI` handoff, blocked automatically during Polkit/Lock modals |
| `kora-notify` | `kntf` | `org.freedesktop.Notifications` v1.2 daemon (strict HTML sanitizer, 50-item RAM history, Screencast Safe-Guard Auto-DND; embeddable in `kora daemon`) |
| `kora-clip` | `kclip` | RAM-only clipboard history (`<= 50` text, `<= 10` PNGs, `<= 8 MiB`), automatically skips password managers & secrets; embeddable in `kora daemon` |
| `kora-osd` | `kosd` | Click-through HUD overlay for Volume/Brightness/Power/CapsLock plus `Meta+P` Display Switcher & `Meta+Shift+Q` Session Power Menu; embeddable in `kora daemon` |
| `kora-polkit` | `kpolkit` | `org.freedesktop.PolicyKit1.AuthenticationAgent` bridging `polkit-agent-helper-1` with `SensitiveModalActive` IPC protection |
| `kora-lock` | `klk` | `ext_session_lock_v1` locker with `PrepareForSleep` race protection (never releases inhibitor before compositor `locked` ack), hotplug output locking, `Session::Unlock` recovery, and `VaultLockAll` broadcast |
| `kora-wall` | `kwall` | `Background` layer-shell wallpaper presenter with KDE KPackage resolution & OKLCH accent sync |
| `kora-ai` | `kai` | Right-anchored privacy-first AI drawer (OpenAI-compatible / DeepSeek / Ollama / Anthropic / Gemini SSE streaming, mandatory `kora-redact` preview, offline Ollama fallback, safe never-auto-execute `Send to KoraShell`, Incognito mode) |
| `kora` | `kctl` | Unified CLI, 3-in-1 `kora daemon`, KDE Plasma 6 Progressive/Pure-KWin switcher, and full ecosystem diagnostics (`kora doctor`) |

---

## Wayland Compositor Support

| Compositor | Layer-Shell | Window/Workspace Sync | Blur | Session Lock | Screenshots |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **KDE Plasma 6 (KWin Wayland)** | Native | `org_kde_plasma_window_management` (UUID, clamped `<= v16`) | `org_kde_kwin_blur_manager` | `ext_session_lock_v1` | `KWin.ScreenShot2` + Portal |
| **Hyprland / Sway / wlroots** | Native | `zwlr_foreign_toplevel_management_v1` + `ext_workspace_manager_v1` | Compositor rules | `ext_session_lock_v1` | `screencopy` + Portal |
| **GNOME (Mutter)** | Fallback (`xdg_toplevel` for `KoraShell`) | Portal | N/A | N/A | XDG Portal |

---

## Security & Memory Architecture

1. **Graded `systemd --user` Sandboxing**:
   - `kora-daemon.service`, `kora-bar.service`, and `kora-wall.service` enforce `NoNewPrivileges=yes`, `MemoryDenyWriteExecute=yes`, `PrivateTmp=yes`, and `RestrictAddressFamilies=AF_UNIX`.
   - `kora-polkit.service` and `kora-lock.service` intentionally omit `NoNewPrivileges=yes` so Linux's `setuid` `polkit-agent-helper-1` and `/sbin/unix_chkpwd` helpers work cleanly; `kora-lock.service` additionally sets `OOMScoreAdjust=-900`.
2. **Core Dump Hygiene Without Breaking KWin**:
   - Uses `setrlimit(RLIMIT_CORE, 0)` + `mlock`/`MADV_DONTDUMP` instead of `PR_SET_DUMPABLE=0`, preserving `/proc/<pid>/exe` readability for KWin privileged interfaces and `SO_PEERCRED` IPC verification.
3. **Decoupled Application Spawning**:
   - `KoraBar` and `KoraLaunch` spawn user applications via `systemd-run --user --scope --slice=app.slice` so child apps never inherit shell cgroups or OOM limits.

---

## Building & Debian Packaging

### Prerequisites

- Rust 1.85+ (`cargo`, `clippy`)
- `dpkg-deb` (for building `.deb` packages)

### Build, Test & Verify

```bash
# Run full workspace unit & 10 MB VT fuzz regression tests
cargo test --workspace

# Enforce zero Clippy warnings across all 23 crates
cargo clippy --workspace --all-targets -- -D warnings

# Build unified Debian .deb package (`kora-desktop_<ver>_<arch>.deb`) into ./dist/
bash scripts/build-deb.sh

# Run headless runtime, IPC, redaction, and zero-hidden-memfd verification
bash scripts/verify-wayland.sh
```

### Install & Activate on Debian / Ubuntu / KDE Plasma 6

```bash
sudo apt install ./dist/kora-desktop_*.deb

# Check Wayland protocols, fonts, helpers, and XDG directories
kora doctor --fix

# Option A: Progressive mode (coexists with Plasma Shell)
kora kde switch --mode progressive

# Option B: Pure KWin mode (fully reversible with `kora kde restore`)
kora kde switch --mode pure-kwin

# Enable Kora user services
systemctl --user enable --now kora-desktop.target
```

---

## CLI Quick Reference

```bash
kora daemon                         # Start 3-in-1 IPC Hub + Notify + OSD + Clip daemon
kora doctor [--fix]                 # Full Wayland, IPC, helper, and XDG diagnostics
kora kde switch --mode progressive  # Sync GTK4/Qt accent bridge in progressive mode
kora kde restore                    # Restore GTK4/KDE defaults cleanly
kora-bar theme dark|light|auto      # Hot-switch theme across all running Kora components
kora-bar lang en|zh                 # Hot-switch English / Chinese across the ecosystem
kora-shell import-ssh-config        # Import ~/.ssh/config into ~/.config/kora/hosts.toml
kora-shell ssh <host>               # Connect via managed 0700 OpenSSH ControlMaster
kora-shell quake toggle             # Toggle Quake dropdown terminal
kora-launch calc "0xFF + sqrt(16)"  # Instant radix/scientific calculator
kora-ai preview-redact "<log>"      # Preview secret & IP redaction before cloud AI calls
```

---

## License

MIT — see [LICENSE](LICENSE) or `Cargo.toml` metadata. Detailed architecture documentation lives in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
