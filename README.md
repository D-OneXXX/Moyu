<div align="center">

[简体中文](README.md) · [English](README.en.md)

<img src="docs/assets/logo.png" width="88" alt="Moyu" />

# Moyu

**本地优先的高性能桌面漫画与 PDF 阅读器。**<br />
零账号、零遥测，支持局域网手机无缝接力与自由画框换肤。

[![Latest Release](https://img.shields.io/github/v/release/D-OneXXX/Moyu?style=flat-square&label=Latest%20Release&color=38A8F8)](https://github.com/D-OneXXX/Moyu/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-38A8F8?style=flat-square)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2B%20%7C%20Linux%20%7C%20macOS%2012%2B-0B111E?style=flat-square)](#下载与安装)
[![Tauri 2 + Rust](https://img.shields.io/badge/Built%20with-Tauri%202%20%2B%20Rust-0B111E?style=flat-square)](https://v2.tauri.app/)
[![i18n](https://img.shields.io/badge/i18n-6%20Languages-8B5CF6?style=flat-square)](#i18n)

[**下载最新版**](https://github.com/D-OneXXX/Moyu/releases/latest) · [功能一览](#features) · [局域网阅读](#web-access) · [自行构建](#build)

</div>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/showcase/hero-desktop-dark.webp" />
  <img src="docs/assets/showcase/hero-desktop-light.webp" alt="Moyu 书库界面：收藏星标、彩色标签胶囊与阅读状态筛选" width="100%" />
</picture>

<p align="center"><sub>界面截图使用仓库内置的原创演示素材，不含任何第三方漫画画面。</sub></p>

<a id="features"></a>

## 为什么选择 Moyu？

<table>
<tr>
<td width="50%" valign="top">

### 📖 极致阅读引擎

- **单页 / 零中缝双页 / 条漫**三种版式；双页支持智能宽页独占、首页封面单独成页、`P` 键奇偶 ±1 重对齐。
- 巨图**先切后缩**、按带加载，绕开 WebView 纹理上限导致的黑屏与白块。
- **离线 PDF.js 阅读**：本机渲染、无原生 PDF 依赖、不执行文档内嵌脚本。
- 末页**无缝接力**下一话或下一卷，不打断阅读节奏。

</td>
<td width="50%" valign="top">

### 📱 局域网跨端阅读（Web Access）

- 一键开启局域网服务，手机 / 平板**扫码即读**；提供免证书 HTTP 极速模式与自签本地 CA 的 HTTPS 模式（HTTP 不加密，仅限可信网络）。
- 移动端**九宫格触控 HUD**、条漫切片、PDF 沉浸阅读；**CAS 进度同步**遇到冲突时提示，绝不静默覆盖。
- 关闭主窗口可**常驻系统托盘**，后台继续提供阅读服务。
- 设备会话只驻留内存，停止服务或退出应用即全部失效。

</td>
</tr>
<tr>
<td width="50%" valign="top">

### 🗂️ 顺手的书库与全格式兼容

- 支持文件夹、ZIP、CBZ、PDF；RAR / CBR 自动**零压缩转码 CBZ**，原包无损保留，重扫复用结果。
- 自动探测 **GB18030 / Shift_JIS / UTF-8** 压缩包文件名编码，并按自然序排列页与章节。
- **收藏置顶、彩色自定义标签、未读 / 在读 / 已读完**秒筛。
- 支持 **OPDS 1.2** 远程书库，连接 Komga、Kavita 等自建服务。

</td>
<td width="50%" valign="top">

### 🎨 画框式皮肤工坊（`.moyuskin`）

- **整页画布 + 内嵌视窗外框**：Default / Ink / Midnight / Pastel 四套纯 CSS 预设。
- 一键选图自制皮肤，或导入 / 导出本地 `.moyuskin` 皮肤包。
- 进入阅读器自动退避为 **0 边距全屏**；皮肤层不遮挡文字、不拦截点击。

</td>
</tr>
<tr>
<td width="50%" valign="top">

### 🌐 开放网页直读与受控内嵌浏览器

- 支持公开图文页、**二级分页画廊**、Telegraph 文章。
- **Telegram 公开频道**：连续相册聚合、内联按钮、目录汇总与频道内搜索。
- 受控内嵌浏览器支持整页大图收集、勾选图片批量成书与多链接队列下载。
- 不内置漫画源；只在用户主动操作时联网，验证码与访问控制不被绕过。

</td>
<td width="50%" valign="top">

### 🔒 本地优先与纵深安全工程

- **Rust + Tauri 2 + SQLite WAL**；严格 CSP、窗口能力隔离、**零遥测**。
- `.mrbackup` 原子备份与跨版本恢复；独立看门狗恢复窗与安全模式。
- 更新包经 **Tauri Updater / Minisign** 签名校验；本地 CA 私钥留存在本机，设备会话只驻留内存。
- 简体中文 / 繁體中文 / English / Español / 日本語 / 한국어 **6 语种**，双主题跟随系统。

</td>
</tr>
</table>

## 界面一瞥

| 画框皮肤工坊 | 零中缝双页阅读 |
| :---: | :---: |
| <img src="docs/assets/showcase/feature-skin-framed.webp" alt="Moyu 画框皮肤工坊：Midnight 午夜霓虹画框与暗色皮肤工坊" width="100%" /> | <img src="docs/assets/showcase/feature-reader-spread.webp" alt="Moyu 零中缝双页阅读器与极简 HUD" width="100%" /> |
| 整页画布 + 内嵌视窗，换肤不挡字、不挡点击。 | 零中缝双页拼合，跨页插画在书脊处保持连续。 |

| 局域网手机接力 |
| :---: |
| <img src="docs/assets/showcase/feature-lan-mobile.webp" alt="Moyu 局域网 Web Reader：手机书库与九宫格触控 HUD" width="100%" /> |
| 同一 Wi-Fi 扫码打开手机阅读器，进度与桌面双向接力。 |

<a id="download"></a>
<a id="download-and-privacy"></a>
<a id="下载与安装"></a>

## 下载与安装

从 [GitHub Releases](https://github.com/D-OneXXX/Moyu/releases/latest) 获取最新版本。当前提供 **Windows x64**、**Linux x86_64** 与 **macOS 12+（Apple Silicon / Intel）**。

> **安装包更名与签名说明**：`v1.0.0` 起安装包统一命名为 **Moyu**，并启用三端统一的新签名密钥。从 `0.21.x` 升级的用户请从 Releases 页面手动下载安装一次，书库数据会自动继承；旧版 `MangaReader` 的卸载条目可手动移除。

### Windows 10 / 11

- 下载 `Moyu_*_x64-setup.exe`（NSIS 安装器），支持覆盖升级。
- 安装器未做 Authenticode 代码签名，SmartScreen 可能提示“未知发布者”。确认文件来自本仓库 Releases 后，点击“更多信息”→“仍要运行”。应用更新包使用独立的签名校验。
- 每个 Release 附带 `SHA256SUMS.txt`。把安装包与校验文件下载到同一目录后：

  ```powershell
  Get-FileHash .\Moyu_*_x64-setup.exe -Algorithm SHA256
  Get-Content .\SHA256SUMS.txt
  ```

  将输出的 SHA256 与 `SHA256SUMS.txt` 中对应文件名一行比对；不一致请不要安装。
- 默认数据目录：`%APPDATA%\com.local.manga-reader`；缓存目录：`%LOCALAPPDATA%\com.local.manga-reader`。

### Linux

- 提供 **AppImage**、**`.deb`**、**`.rpm`** 三种包；采用长期关键修复维护策略。
- `.deb` / `.rpm` 请通过系统包管理器安装与升级；**AppImage** 可使用应用内更新。
- 部分发行版运行 AppImage 需要 FUSE 2：安装 `libfuse2`（新版本发行版可能名为 `libfuse2t64`）。
- 每个 Release 附带 `SHA256SUMS.txt`，覆盖 `.deb` / `.rpm` / `.AppImage`（不含签名与 `latest.json`）。在下载目录执行：

  ```bash
  sha256sum -c SHA256SUMS.txt
  ```

- 默认数据目录：`~/.local/share/com.local.manga-reader`；缓存目录：`~/.cache/com.local.manga-reader`。

### macOS 12+

- 提供 **Apple Silicon（arm64）** 与 **Intel（x86_64）** 两种 `.dmg`；打开后把 **`Moyu.app`** 拖入「应用程序」。
- 应用未做 Apple Developer ID 公证，首次启动会被 Gatekeeper 拦截。二选一放行：
  - 在「系统设置 → 隐私与安全性」底部点击「仍要打开」；或
  - 在终端执行：

    ```bash
    xattr -cr /Applications/Moyu.app
    open /Applications/Moyu.app
    ```

- 每个 Release 附带 `SHA256SUMS.txt`，覆盖两架构的 `.dmg` 与 `.app.tar.gz`。在下载目录执行：

  ```bash
  shasum -a 256 -c SHA256SUMS.txt
  ```

- 应用内更新使用 Tauri updater 的独立签名校验；未公证不影响更新包完整性验证。
- 默认数据目录：`~/Library/Application Support/com.local.manga-reader`；缓存目录：`~/Library/Caches/com.local.manga-reader`。

<details>
<summary><b>默认数据与皮肤包位置（备份 / 排查用）</b></summary>

| 内容 | Windows | Linux | macOS |
| --- | --- | --- | --- |
| 书库数据库 `library.db` | `%APPDATA%\com.local.manga-reader` | `~/.local/share/com.local.manga-reader` | `~/Library/Application Support/com.local.manga-reader` |
| 渲染 / 在线缓存 | `%LOCALAPPDATA%\com.local.manga-reader` | `~/.cache/com.local.manga-reader` | `~/Library/Caches/com.local.manga-reader` |
| `.moyuskin` 皮肤包 | `<数据目录>\skins\<skin_id>\` | `<数据目录>/skins/<skin_id>/` | `<数据目录>/skins/<skin_id>/` |

`.mrbackup` 只包含净化后的书库记录、阅读进度、统计与白名单偏好，**不包含漫画原文件、图片缓存或在线请求头**。

</details>

<a id="quickstart"></a>

## 快速上手

1. 打开 Moyu，选择“添加文件夹”或“添加书籍”，导入漫画目录 / ZIP / CBZ / PDF。
2. 双击封面开始阅读；单页、双页、条漫随时切换，`P` 键可重对齐双页。
3. 在“设置 → 画框皮肤”里挑一套预设，或导入自己的 `.moyuskin` 皮肤包。
4. 移动端接力阅读见下一节。

<a id="web-access"></a>

## 局域网阅读（Web Access）

1. 在桌面端打开“设置 → 局域网阅读”，选择传输模式：
   - **HTTP 极速模式**：免证书，同一 Wi-Fi 扫码即读；不加密，仅限可信局域网。
   - **HTTPS 模式**：使用本机自签 CA 加密传输，同样通过设备配对授权。
2. 手机 / 平板扫描二维码或打开显示的局域网地址。
3. 按提示完成配对，并在桌面端批准你信任的设备。
4. 手机端即可浏览书库、阅读条漫与 PDF，并与桌面同步进度；冲突时会提示选择，而不是覆盖。
5. 关闭主窗口后，可让应用驻留系统托盘继续提供阅读服务；停止服务会立即断开全部设备。

> 局域网会话只保存在内存中；应用不会上传书库、阅读内容或统计数据。

<a id="development"></a>
<a id="build"></a>

## 自行构建

需要 **Node.js 22+**、稳定版 Rust、Tauri 2 平台依赖；Windows 还需 WebView2，macOS 需 Xcode Command Line Tools。

```bash
npm ci
npm run tauri dev        # 启动开发窗口
npm run build:community  # 无签名本地打包（不生成官方更新产物）
```

完整验证命令：

```bash
npx tsc --noEmit
cargo test --lib --manifest-path src-tauri/Cargo.toml
node tests/qa/run-qa.mjs --suite=static
```

更多贡献说明见 [CONTRIBUTING.md](CONTRIBUTING.md)，架构说明见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

<a id="i18n"></a>

## 多语言与外观

- 简体中文、繁體中文、English、Español、日本語、한국어 六套完整界面。
- 明亮 / 深色 / 跟随系统三档主题；晴空蓝胶囊视觉体系。
- 画框皮肤与主题互不干扰：皮肤只管画布与外框，内容区始终保持可读。
- 自制与分享 `.moyuskin` 请参考 [docs/SKIN_GUIDE.md](docs/SKIN_GUIDE.md)（schema 1 契约已冻结）。

## 安全与隐私

- **本地优先**：没有账号体系、没有云书库、没有后台遥测，也不会上传阅读内容。
- 网络访问只在用户主动操作时发生：在线阅读、内嵌浏览器、手动检查更新。
- 生产构建使用严格 CSP；恢复窗、内嵌浏览器窗与主窗能力隔离。
- 漏洞请通过 [GitHub 私密安全公告](https://github.com/D-OneXXX/Moyu/security/advisories/new) 报告，不要开公开 Issue。

详见 [SECURITY.md](SECURITY.md) 与 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## 许可证与致谢

- 项目自有代码与素材采用 [MIT License](LICENSE)。
- 第三方依赖与字体、图标、PDF.js 等许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) 与 [NOTICE.md](NOTICE.md)。
- **UnRAR 组件边界**：RAR 解压引擎来自 UnRAR 源码，适用其自身条款，包括不得用于开发 RAR 兼容压缩器或重建 RAR 压缩算法。全文见 [docs/licenses/unrar-rs.txt](docs/licenses/unrar-rs.txt)。
- 早期版本的许可历史见 [docs/license-history.md](docs/license-history.md)。

<div align="center"><sub>Moyu · 把喜欢的漫画，留在自己的书库里。</sub></div>
