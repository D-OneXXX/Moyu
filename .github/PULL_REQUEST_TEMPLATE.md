## 关联 Issue

<!-- 必须写 Closes #<issue>，合并后自动关闭对应 Issue；Dependabot / Renovate 等自动化 PR 免填。 -->
<!-- 纯跟踪型 PR（不关闭 Issue）可写 Refs #<issue>，并说明为何不关闭。 -->

Closes #

## 变更类型

- [ ] 新功能（feat）
- [ ] Bug 修复（fix）
- [ ] 重构 / 性能（refactor / perf）
- [ ] 文档 / 素材（docs）
- [ ] 构建 / 依赖 / CI（chore）
- [ ] 其他（请在变更范围中说明）

## 变更范围

<!-- 只写本 Issue 范围内的改动；相邻但本次不处理的问题请明确标为「不包含」。 -->

## 验证

<!-- 至少执行与改动相关的检查；未执行的项不要勾选，并在下方写明原因。 -->

- [ ] `npx tsc --noEmit`
- [ ] `cargo test --lib --manifest-path src-tauri/Cargo.toml`
- [ ] `node tests/qa/run-qa.mjs --suite=static`（或按影响选择的 QA 套件）
- [ ] `npm run build`
- [ ] 手工验证（请描述场景、平台与结果）

```text
实际执行的命令与结果、未执行项及原因。
```

## 数据与隐私

- [ ] 不涉及书库、阅读进度、SQLite、备份、缓存或文件删除
- [ ] 不新增未脱敏的路径、书名、Cookie、Token、请求头或完整 URL 日志
- [ ] 不改变「会话级在线请求头仅驻留内存」的约束
- [ ] 不引入账号、云同步、后台上传或遥测
- [ ] 截图与日志不包含第三方漫画画面或个人书库内容

## 多语言与错误码

- [ ] 不涉及界面文案或用户可见错误
- [ ] 新增 / 修改文案已同步 6 套字典（zh-CN、zh-TW、en、es、ja、ko）
- [ ] 新增后端错误码使用稳定 kebab-case，并已加入前端本地化映射
- [ ] 双主题与胶囊视觉在亮色 / 深色下均已检查

## 发布影响

- [ ] 不需要版本 bump
- [ ] 需要版本 bump，已用 `npm run version:sync -- X.Y.Z` 同步
- [ ] 影响 Updater / 签名 / 安装器 / 公开更新通道（需维护者单独发布审批）
- [ ] 涉及公开发布时，Release Notes 已按 `.github/RELEASE_NOTES_TEMPLATE.md` 写成双语

## 风险与回滚

<!-- 最坏情况、触发条件、如何停止或回滚、是否需要用户数据保护措施。 -->

## 提交前自检

- [ ] PR 只包含关联 Issue 的范围，未混入无关改动
- [ ] 未删除测试、未降低断言、未静默跳过失败检查
- [ ] 未推送 `v*` 发布标签；发布流程由维护者审批执行
- [ ] 已阅读 [CONTRIBUTING.md](https://github.com/D-OneXXX/Moyu/blob/main/CONTRIBUTING.md) 与 [SECURITY.md](https://github.com/D-OneXXX/Moyu/blob/main/SECURITY.md)
