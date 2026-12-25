<div align="center">

<img src="assets/icons/png/laterterm-256.png" alt="LaterTerm Logo" width="104" height="104">

# LaterTerm

[![Rust](https://img.shields.io/badge/Rust-1.94+-orange.svg)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20%7C%20macOS-lightgrey)]()
[![CI](https://github.com/ailater/LaterTerm/actions/workflows/ci.yml/badge.svg)](https://github.com/ailater/LaterTerm/actions/workflows/ci.yml)

**跨平台 GPU 终端 · Rust + GPUI · 远程服务器管理 · 终端内文件传输**

为中文开发者打造的原生终端：Deepin 终端的功能 × Tabby 的颜值 × 原生的性能。

[特性](#特性) · [配置](#配置) · [安装](#安装) · [开发](#开发)

</div>

## 特性

### 终端本体

- ⚡ **GPU 渲染** — GPUI 文本管线，连字 / CJK / emoji / HiDPI 原生支持
- 🧩 **多标签 + 嵌套分屏** — H/V 任意分屏（Ctrl+J/K）、焦点循环、标签栏 × / 窗格角标双级关闭
- ⌨️ **中文 IME** — 预编辑下划线浮层 + 候选框光标跟随
- 🔍 **回滚搜索** — 10 万行缓冲 + Ctrl+Shift+F 全文搜索（含 CJK 宽字符）
- 🏷️ **提示符标记** — OSC 133 shell 集成：Alt+Shift+↑/↓ 在命令提示符间跳转，命令失败标签红点
- 🎨 **主题热加载** — TOML 配置即时生效，Tokyo Night 起步
- 📢 **广播输入** — Ctrl+Shift+B 多窗格同步键入，多台服务器跑同一命令

### 远程会话与文件传输

- 🌐 **SSH 连接** — 密码 / 私钥文件 / ssh-agent 三种认证；跳板机链（已支持 ProxyJump 语义，服务器面板跳板配置待接线）
- 🔐 **主机密钥 TOFU** — 兼容 OpenSSH known_hosts，变更硬拒绝
- 📦 **GBK / GB18030 转码** — 遗留中文服务器直连即读
- 📁 **SFTP 通道** — 列目录 / 上传 / 下载 / 进度回调
- ⇄ **终端内文件传输** — ZMODEM（rz/sz 兼容，lrzsz 检测串自动触发）与 trzsz（trz/tsz 接收含 MD5 校验、R 触发上传）

### 效率工具

- ⌘ **快捷命令操作台** — 参数化模板、安全 shell 转义、预览确认、每命令独立快捷键（应用内绑定 + 冲突检测）
- 🔑 **内建 TOTP** — RFC 6238，密钥入系统密钥环，跳板机二次验证一键完成
- 🖥️ **服务器管理** — 添加 / 编辑 / 连接 / 删除，支持粘贴 `ssh user@host -p 22` 回填；密码存密钥环不落盘
- 📥 **配置迁移** — XShell `.xsh` 会话目录树导入、deepin-terminal 命令模板与服务器一键迁移
- 🤖 **AI 助手** — 双协议流式对话、模型列表拉取、工具调用代理、图片多模态与会话管理

## 配置

配置文件在 `~/.config/laterterm/settings.toml`，自定义主题放 `~/.config/laterterm/themes/*.toml`（同名覆盖内置主题），改动即时生效。内置 Tokyo Night / Tokyo Night Storm / Gruvbox Dark / Pure White / Forest Green 五套主题，支持色板预览。

设置面板按「外观 · 字体 · 主题 · 快捷键 · 终端 · 服务器 · AI · 同步 · 关于 · 更新」单页组织；SSH 密码与 TOTP 密钥只进系统密钥环，不落盘。

| Tokyo Night · 暗色 | forest-green · 森绿 |
| :---: | :---: |
| ![Tokyo Night 主题](assets/screenshots/ai-assistant.png) | ![forest-green 主题](assets/screenshots/forest-green.png) |

<details>
<summary>Shell 集成（OSC 133 提示符标记）</summary>

设置中的「Shell 集成」（默认开启）会向**新开的本地 bash** 会话注入 `PROMPT_COMMAND` / `PS0`，自动发送 OSC 133（提示符 A / 命令开始 C / 结束 D+退出码）与 OSC 7（cwd），以支持提示符跳转与失败红点。若 `~/.bashrc` 重新赋值了这两个变量，注入会被静默覆盖，需手工补上相同序列；zsh / fish 不自动注入。

zsh 可在 `~/.zshrc` 手工安装等价钩子（`laterterm_precmd` 必须排在 `precmd_functions` 数组头部，避免把 powerlevel10k 等函数的返回值误当命令退出码）：

```sh
precmd_functions=(laterterm_precmd $precmd_functions)
laterterm_precmd() { printf '\e]133;D;%s\a' "$?"; printf '\e]133;A\a'; printf '\e]7;file://%s\a' "$PWD"; }
preexec_functions+=(laterterm_preexec)
laterterm_preexec() { printf '\e]133;C\a'; }
```

fish 较新版本自带 OSC 133 支持，无需额外配置。终端还解析 OSC 9 / OSC 777 桌面通知（由「响铃系统通知」开关控制，默认关）与 OSC 9;4 进度上报（仅解析、暂不上 UI）；这类序列需由应用或脚本自行发送，无 shell 级通用上报机制。

</details>

## 安装

从 [Releases](https://github.com/ailater/LaterTerm/releases/latest) 下载对应平台包：

| 平台 | 文件 |
|------|------|
| Linux x64 | `laterterm-*-x86_64-unknown-linux-gnu.tar.xz` |
| macOS（Intel + Apple Silicon） | `laterterm-*-universal2-apple-darwin.dmg` |
| Windows x64 | `laterterm-*-x86_64-pc-windows-msvc.zip`（🧪 实验性） |

Linux 解压即运行：

```bash
tar -xJf laterterm-*-linux-gnu.tar.xz
./laterterm-*/laterterm
```

从源码构建（Rust 工具链由 `rust-toolchain.toml` 钉在 1.94）：

```bash
git clone https://github.com/ailater/LaterTerm.git && cd LaterTerm
cargo run --release
```

Linux 构建依赖：

```bash
sudo apt-get install -y libxkbcommon-dev libxkbcommon-x11-dev \
  libwayland-dev libx11-dev libasound2-dev libudev-dev libfontconfig1-dev
```

> 图标资源、Linux 桌面集成与 Windows/macOS 原生构建边界见 [跨平台与品牌资源](docs/platforms.md)；Windows/macOS 资源已准备不等于原生运行已验收。

## 开发

| 层 | 选型 |
|----|------|
| UI 框架 | [GPUI](https://github.com/zed-industries/zed)（Zed 同款渲染） |
| VT 仿真 | [alacritty_terminal](https://github.com/alacritty/alacritty) |
| PTY | portable-pty |
| SSH / SFTP | russh + russh-sftp |
| ZMODEM | [rzsz](https://github.com/kookob/rzsz)（lrzsz 现代 Rust 重写） |
| 编码转换 | encoding_rs（GBK / GB18030） |
| 凭据 | 系统密钥环（keyring） |

crate 划分与架构说明见 [docs/architecture.md](docs/architecture.md)，路线图见 [docs/roadmap.md](docs/roadmap.md)。推送前运行 `script/gate.sh`（等价于 CI 的 fmt / clippy / test）。

## License

[MIT](LICENSE)
