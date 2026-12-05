#!/usr/bin/env node
/**
 * 合并 Tauri updater 清单（`latest.json`）。
 *
 * 三端共用同一个 `vX.Y.Z` Release 时，Windows 与 macOS 都会写 `latest.json`。
 * 后写的平台必须保留先写平台的 `platforms` 条目，否则另一端的客户端会
 * 静默丢失更新。本工具只做纯 JSON 合并：读入已有清单（可选）、写入/覆盖
 * 本平台的平台键，并按 `pub_date` 刷新时间。
 *
 * 用法：
 *   node scripts/release-governance/merge-updater-manifest.mjs \
 *     --manifest candidate/latest.json --out candidate/latest.json \
 *     --version 1.0.0 \
 *     --platform windows-x86_64 --artifact candidate/Moyu_1.0.0_x64-setup.exe \
 *     --url https://github.com/D-OneXXX/Moyu/releases/download/v1.0.0/Moyu_1.0.0_x64-setup.exe
 *
 * 签名从 `<artifact>.sig` 读取；缺失或为空直接失败关闭。
 */
import fs from "node:fs";
import path from "node:path";

const SEMVER = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;

export function mergeUpdaterManifest(existing, input, readSignature) {
  const version = String(input.version || "");
  if (!SEMVER.test(version)) throw new Error(`版本号非法：${version}`);
  if (existing && existing.version && existing.version !== version) {
    throw new Error(
      `已有清单版本 ${existing.version} 与本次 ${version} 不一致，拒绝混写`,
    );
  }
  const platforms = { ...(existing?.platforms || {}) };
  const entries = Array.isArray(input.platforms) ? input.platforms : [];
  if (entries.length === 0) throw new Error("至少需要一个平台条目");
  for (const entry of entries) {
    const name = String(entry.name || "").trim();
    if (!name) throw new Error("平台条目的 name 不能为空");
    const url = String(entry.url || "").trim();
    if (!/^https:\/\//.test(url)) {
      throw new Error(`平台 ${name} 的 url 必须是 https 链接`);
    }
    const signature = String(readSignature(entry.artifact)).trim();
    if (!signature) throw new Error(`平台 ${name} 的签名文件为空`);
    platforms[name] = { signature, url };
  }
  return {
    version,
    ...(existing?.notes || input.notes ? { notes: input.notes ?? existing.notes } : {}),
    pub_date: input.pubDate || new Date().toISOString(),
    platforms,
  };
}

function parseArgs(argv) {
  const args = { platforms: [], artifacts: [], urls: [] };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (!arg.startsWith("--")) continue;
    const key = arg.slice(2);
    const value = argv[index + 1];
    if (value === undefined || value.startsWith("--")) continue;
    index += 1;
    if (key === "platform") args.platforms.push(value);
    else if (key === "artifact") args.artifacts.push(value);
    else if (key === "url") args.urls.push(value);
    else args[key] = value;
  }
  return args;
}

function main(argv) {
  const args = parseArgs(argv);
  if (!args.manifest || !args.version) {
    console.error("[updater-merge] 缺少 --manifest 或 --version");
    return 2;
  }
  if (
    args.platforms.length === 0 ||
    args.platforms.length !== args.artifacts.length ||
    args.platforms.length !== args.urls.length
  ) {
    console.error("[updater-merge] --platform / --artifact / --url 必须一一对应");
    return 2;
  }
  const existingPath = path.resolve(args.manifest);
  const existing = fs.existsSync(existingPath)
    ? JSON.parse(fs.readFileSync(existingPath, "utf8"))
    : null;
  try {
    const merged = mergeUpdaterManifest(
      existing,
      {
        version: args.version,
        notes: args.notes,
        platforms: args.platforms.map((name, index) => ({
          name,
          artifact: args.artifacts[index],
          url: args.urls[index],
        })),
      },
      (artifact) => {
        const sigPath = `${artifact}.sig`;
        if (!fs.existsSync(sigPath)) {
          throw new Error(`缺少签名文件：${sigPath}`);
        }
        return fs.readFileSync(sigPath, "utf8");
      },
    );
    const outPath = path.resolve(args.out || args.manifest);
    fs.writeFileSync(outPath, `${JSON.stringify(merged, null, 2)}\n`, "utf8");
    console.log(
      `[updater-merge] 写入 ${outPath}：${Object.keys(merged.platforms).join(", ")}`,
    );
    return 0;
  } catch (error) {
    console.error(`[updater-merge] ${error.message}`);
    return 1;
  }
}

if (process.argv[1] && import.meta.url.endsWith(path.basename(process.argv[1]))) {
  process.exitCode = main(process.argv.slice(2));
}