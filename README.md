# Sayline

[![License](https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square)](LICENSE)
[![Status](https://img.shields.io/badge/status-alpha-orange?style=flat-square)](#)
[![Platform](https://img.shields.io/badge/platform-Linux%20X11-lightgrey?style=flat-square)](#已知边界)

Linux 桌面语音输入工具。按住全局热键说话，松开后识别文字自动写入当前输入框。

复用本机已登录的 ZCode 桌面端登录态与 ASR 服务，不修改 ZCode 安装。

> [!WARNING]
> Sayline 是非官方项目，与 Z.ai 无关联，也未获其授权或背书。
> 它读取本机已登录 ZCode 的凭据，并直接调用 ZCode 的 ASR 接口。
> ZCode 用户协议禁止反向工程、绕过安全措施、冒充客户端，以及传播规避方法。
> 公开使用或分发本工具可能违反该协议，并导致 ZCode 账号被限流、冻结或封禁。
> 仅在你理解并自行承担这些风险时使用。本项目不提供任何担保。

## 功能

- 按住 `Ctrl+Alt+Space` 说话，松开即识别，自动粘贴到当前焦点输入框。
- 悬浮胶囊显示录音状态与音量波形，不抢输入框焦点。
- 历史记录保存在本机 SQLite，可搜索、复制、删除，导出 Markdown / JSON。
- 音频文件转写：wav / mp3 / flac / ogg / m4a / aac / opus / webm。
- 替换规则、中文 / English 识别语言、热键与服务地址可配置。
- 浅色 / 深色 / 跟随系统主题。
- 托盘入口；支持只驻留托盘启动，关闭窗口不退出进程。
- 附带 `sayline-mcp`：stdio MCP server，向 agent 暴露音频转写工具，长音频自动分段。

## 依赖

- Linux X11 桌面。Wayland 下全局热键与模拟粘贴不可用。
- 已安装并登录 ZCode 桌面端（读取 `~/.zcode/v2/credentials.json` 与系统 keyring）。
- 录音后端之一：`parec`（PulseAudio / PipeWire）、`pw-record`（PipeWire）、`arecord`（ALSA）。
- 自动粘贴需要 `xdotool`。

## 构建

需要 Rust 1.90+、Node 20+、pnpm，以及以下系统库：

```text
libwebkit2gtk-4.1-dev  libgtk-3-dev  librsvg2-dev
libayatana-appindicator3-dev  patchelf  dpkg-deb
```

```bash
cd impl
pnpm install
pnpm tauri build --bundles deb
```

产物在 `impl/src-tauri/target/release/bundle/deb/`。

安装与卸载：

```bash
sudo dpkg -i impl/src-tauri/target/release/bundle/deb/Sayline_*.deb
sudo dpkg -r sayline
```

## 使用

1. 打开 ZCode 桌面端并完成登录。
2. 启动 `sayline`。界面显示「ZCode 已连接」表示登录态读取成功。
3. 在任意应用中按住 `Ctrl+Alt+Space` 说话，松开后文字写入当前焦点输入框。
4. 设置页可改热键、语言、自动粘贴、主题、替换规则与文件转写速度。

配置：`~/.config/sayline/settings.json`
历史库：`~/.local/share/sayline/history.db`

### 托盘与自启动

`sayline --tray`（别名 `--hidden`）只注册托盘与全局热键，不显示主窗口；托盘不可用时
回退显示主窗口。关闭窗口会隐藏到托盘，托盘菜单可显示窗口或退出。

自启动可写 `~/.config/autostart/sayline.desktop`：

```ini
[Desktop Entry]
Type=Application
Name=Sayline
Exec=sayline --tray
Icon=sayline
Terminal=false
X-GNOME-Autostart-enabled=true
X-GNOME-Autostart-Delay=20
```

同一时刻只运行一个实例：重复启动会唤醒已运行的实例并立即退出。

## MCP

`/usr/bin/sayline-mcp` 是 stdio MCP server，暴露一个工具：

`transcribe_audio_file(path, language?, max_segment_seconds?, include_segments?)`

- 默认返回纯文本；`include_segments=true` 时返回 `{text, segments:[{index,start_ms,end_ms,text}]}`。
- 时间戳来自分段边界，不是识别引擎的句级时间。
- 长音频按服务端下发的单段上限自动分段并顺序拼接；超限自动减半重试。
- 同一时刻只允许一个转写任务。

注册到 ZCode（`~/.zcode/cli/config.json` 的 `mcp.servers`）：

```json
"sayline": {
  "type": "stdio",
  "command": "/usr/bin/sayline-mcp",
  "args": [],
  "enabled": true,
  "timeoutMs": 3600000
}
```

应用设置页的「MCP 转写」区只显示安装与注册状态并生成上面的片段，不写入 ZCode 配置。

## 数据与隐私

- 录音以 16 kHz 单声道 PCM16 流式发往 ZCode 的 ASR 服务；音频会到达 ZCode 及其上游
  provider，服务端是否留存与留存多久由它们决定，Sayline 无法控制。
- Sayline 不保存音频；历史库只保存识别文本、时长与来源。
- 识别文本会写入系统剪贴板，自动粘贴期间保留约 120 秒，其他应用可能读取。
- 历史库以明文 SQLite 保存在本机，可单条删除或全部清空。
- 日志不记录识别文本、音频、ticket 或 JWT。

## 已知边界

- 只支持 X11。Wayland 下的全局热键与模拟粘贴不可用。
- 悬浮胶囊的透明背景依赖桌面合成器；无合成器环境会显示黑色底色。
- 识别语言跟随 ZCode ASR 支持范围：`zh-CN` / `en-US`。
- 文件转写按实时节奏分块发送，最高 4×；服务端仍可能限流。
- ZCode 凭据格式随版本变化；读取失败时先重启并重新登录 ZCode。
- 不支持 HTTP 代理下的 WebSocket 与自定义 CA。
- 热键、悬浮胶囊、自动粘贴、历史导出、主题目前只在隔离测试环境验证过，
  尚未在真实桌面逐项复验。

## 风险与合规

- 本项目不是 Z.ai 官方客户端，未获授权或背书。
- [ZCode 用户协议](https://zcode.z.ai/cn/terms)限制反向工程、绕过安全措施、冒充客户端
  和传播规避方法；本工具直接调用 ASR 接口的方式可能与这些条款冲突。
- 使用本工具可能使你的 ZCode 账号被限流、冻结或封禁；作者不承担由此产生的损失。
- 如果你不同意这些风险，请不要使用或分发本项目。

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。第三方组件许可见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)，
上游参考关系见 [NOTICE](NOTICE)。
