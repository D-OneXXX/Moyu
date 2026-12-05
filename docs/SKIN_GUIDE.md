# Moyu `.moyuskin` 皮肤包指南（1.x 契约冻结）

本文档是 Moyu 1.x 系列公开的皮肤包格式契约。`.moyuskin` 文件本质是一个 ZIP
归档，只描述「整页背景画布 + 内嵌视窗外框（Framed Viewport）」；不包含漂浮挂件、
不替换左上角 `Moyu` 图标，也不会执行任何脚本。

> **冻结范围**：`schema: 1` 的字段、CSS token 白名单、图片与体积上限在 1.x
> 内保持向后兼容。新增字段或 token 必须提升 `schema`，旧版本会拒绝未知字段，
> 不会静默忽略。

## 1. 目录结构

归档根目录直接放置清单与素材，不要再套一层文件夹：

```text
my-skin.moyuskin
├─ skin.json          # 必需，UTF-8 JSON，schema = 1
├─ backdrop.webp      # 必需：整页背景画布
├─ frame.png          # 可选：内嵌视窗外框（建议透明 PNG）
└─ preview.webp       # 可选：设置页预览图
```

| 限制 | 值 |
| --- | --- |
| ZIP 条目数 | ≤ 16（不含目录条目；目录条目本身会被拒绝） |
| 整包体积 | 压缩前后均 ≤ 16 MiB |
| `skin.json` | ≤ 64 KiB |
| 单张图片 | ≤ 4 MiB，单边 ≤ 4096 px |
| 图片格式 | PNG / JPEG / WebP；**禁止 SVG** |
| 路径 | 只能是归档内相对路径；拒绝绝对路径、`..`、反斜杠、符号链接、加密条目与重复条目 |

素材以文件形式保存在 `<数据目录>/skins/<skin_id>/`，不会写入 SQLite；
localStorage 只保存轻量 `mr-skin = <skin_id>`。

## 2. `skin.json` 字段

严格模式：出现未知字段会直接拒绝。

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `schema` | number | 是 | 必须为 `1` |
| `id` | string | 是 | 1–64 位小写字母、数字或连字符，首尾非连字符；`default` / `ink` / `midnight` / `pastel` 为保留 id |
| `name` | string 或本地化对象 | 是 | 纯文本 ≤ 80 字符；本地化对象只能用 `zh-CN` / `zh-TW` / `en` / `es` / `ja` / `ko`，且至少一项 |
| `author` | string | 否 | ≤ 80 字符，可为空 |
| `description` | string 或本地化对象 | 否 | ≤ 280 字符 |
| `colorScheme` | string | 否 | `light` / `dark` / `both`，默认 `both` |
| `tokens` | object | 是 | 只允许下表白名单键；最多 16 项 |
| `assets` | object | 是 | `backdrop` 必填；`frame`、`preview` 可选 |

`name` / `description` 的本地化写法示例：

```json
"name": {
  "zh-CN": "我的纸框",
  "zh-TW": "我的紙框",
  "en": "My Paper Frame",
  "es": "Mi marco de papel",
  "ja": "マイ紙フレーム",
  "ko": "내 종이 프레임"
}
```

## 3. 白名单 CSS tokens

键名固定，值只接受下列受限格式。所有值最长 160 字符；出现 `url(`、
`expression`、`javascript:`、`@import`、`\`、`{`、`}` 或 `;` 一律拒绝。

| Token | 允许值 |
| --- | --- |
| `--mr-skin-viewport-inset` | 1–4 个像素值，每个 0–64px（如 `24px`、`16px 24px`） |
| `--mr-skin-viewport-radius` | 0–64px |
| `--mr-skin-surface-opacity` | `0.7`–`1.0` |
| `--mr-skin-surface-blur` | 0–32px |
| `--mr-skin-surface-bg` | `transparent`、`#RGB[A]` / `#RRGGBB[AA]`、`rgb()/rgba()/hsl()/hsla()`，或下列主题变量 |
| `--mr-skin-surface-tint` | 同上 |
| `--mr-skin-canvas-bg` | 同上 |
| `--mr-skin-backdrop-size` | `cover` / `contain` / `auto`、0–100%、0–4096px；1–2 个值 |
| `--mr-skin-frame-size` | 同上 |
| `--mr-skin-backdrop-position` | `center/top/bottom/left/right`、0–100%、0–4096px；1–2 个值 |
| `--mr-skin-frame-position` | 同上 |

允许的主题变量只有：`var(--sh-card)`、`var(--sh-background)`、
`var(--sh-primary)`、`var(--sh-border)`、`var(--sh-foreground)`、
`var(--sh-secondary)`、`var(--sh-muted)`。

`rgb()/rgba()/hsl()/hsla()` 内部只允许数字、`.`、`,`、`/`、`%` 与空格，
不接受嵌套函数或变量。

## 4. 最小可复制模板

`skin.json`：

```json
{
  "schema": 1,
  "id": "my-paper-frame",
  "name": {
    "zh-CN": "我的纸框",
    "en": "My Paper Frame"
  },
  "author": "your-name",
  "description": {
    "zh-CN": "暖色纸张背景与细线画框。",
    "en": "Warm paper backdrop with a fine frame."
  },
  "colorScheme": "both",
  "tokens": {
    "--mr-skin-viewport-inset": "24px",
    "--mr-skin-viewport-radius": "24px",
    "--mr-skin-surface-opacity": "0.92",
    "--mr-skin-surface-blur": "14px",
    "--mr-skin-surface-bg": "#f6efe3",
    "--mr-skin-surface-tint": "var(--sh-card)",
    "--mr-skin-canvas-bg": "#e8dcc8",
    "--mr-skin-backdrop-size": "cover",
    "--mr-skin-backdrop-position": "center"
  },
  "assets": {
    "backdrop": "backdrop.webp",
    "frame": "frame.png",
    "preview": "preview.webp"
  }
}
```

打包（仓库根目录或素材目录均可）：

```bash
zip -r my-paper-frame.moyuskin skin.json backdrop.webp frame.png preview.webp
```

然后在「设置 → 常规与外观 → 界面皮肤与画框主题」中导入。导入会先在 staging
目录完成全部校验，再原子改名到 `skins/<skin_id>/`；失败不会留下半个皮肤包。

## 5. 导入/导出与排错

- 同一 `id` 已安装时返回 `skin-already-installed`；请先删除旧包或提升 `id`。
- 清单字段、token 或图片不合法时分别返回 `skin-manifest-invalid`、
  `skin-token-invalid`、`skin-unsupported-format`、`skin-dimension-too-large` 等稳定码，
  前端会显示六语本地化说明。
- 导出会重新打包清单与引用图片；`.mrbackup` 只迁移 `mr-skin` id，不包含皮肤图片。
- 删除当前激活皮肤时，前端立即回落到 `default` 并写入 `mr-skin=default`。
- `/reader/:id` 不挂载画框视窗，沉浸阅读始终全屏全宽；离开阅读器后恢复所选皮肤。

## 6. 安全边界

- 皮肤只生成 CSS 变量与 `data:image/(png|jpeg|webp)` 素材 URL；生产 CSP 不放宽。
- 背景层与外框层始终 `pointer-events: none`，不会遮挡阅读点击。
- 不接受 SVG、脚本、外部 URL、`@import` 与任意 CSS 注入。
- 图片只以文件形式存在于应用数据目录，不上传、不写日志、不进入诊断导出。