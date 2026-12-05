#!/usr/bin/env node
/**
 * 合并三端安装包的 `SHA256SUMS.txt`。
 *
 * 每个平台的候选只知道自己产出的安装包；共用同一个 `vX.Y.Z` Release 时，
 * 后跑的平台必须先把 Draft 中已有的清单拉下来，再追加本平台条目。合并
 * 规则：按文件名去重（同名取最新写入的摘要）、按文件名排序、保留旧行。
 *
 * 用法：
 *   node scripts/release-governance/merge-sha256sums.mjs \
 *     --dir candidate --existing SHA256SUMS.txt --out SHA256SUMS.txt
 */
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

/** 参与校验和的安装包；排除 .sig、清单与治理文件。 */
export const INSTALLER_PATTERN = /\.(exe|deb|rpm|AppImage|dmg|app\.tar\.gz)$/;

export function parseSumLines(text) {
  const entries = new Map();
  for (const line of String(text || "").split(/\r?\n/)) {
    const match = /^([0-9a-f]{64})  (.+)$/.exec(line.trim());
    if (!match) continue;
    entries.set(match[2], match[1]);
  }
  return entries;
}

export function mergeSumLines(existingText, generated) {
  const merged = parseSumLines(existingText);
  for (const [name, sha256] of generated) merged.set(name, sha256);
  return [...merged.entries()]
    .sort(([left], [right]) => left.localeCompare(right))
    .map(([name, sha256]) => `${sha256}  ${name}`)
    .join("\n") + "\n";
}

export function digestInstallerDir(dir) {
  const entries = new Map();
  for (const name of fs.readdirSync(dir)) {
    if (!INSTALLER_PATTERN.test(name)) continue;
    const full = path.join(dir, name);
    if (!fs.statSync(full).isFile()) continue;
    entries.set(
      name,
      crypto.createHash("sha256").update(fs.readFileSync(full)).digest("hex"),
    );
  }
  if (entries.size === 0) throw new Error(`目录 ${dir} 没有安装包可计算摘要`);
  return entries;
}

function parseArgs(argv) {
  const args = {};
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (!arg.startsWith("--")) continue;
    const key = arg.slice(2);
    const value = argv[index + 1];
    if (value === undefined || value.startsWith("--")) continue;
    args[key] = value;
    index += 1;
  }
  return args;
}

function main(argv) {
  const args = parseArgs(argv);
  if (!args.dir) {
    console.error("[sums-merge] 缺少 --dir");
    return 2;
  }
  try {
    const existing = args.existing && fs.existsSync(args.existing)
      ? fs.readFileSync(args.existing, "utf8")
      : "";
    const merged = mergeSumLines(existing, digestInstallerDir(args.dir));
    const outPath = path.resolve(args.out || path.join(args.dir, "SHA256SUMS.txt"));
    fs.writeFileSync(outPath, merged, "utf8");
    console.log(`[sums-merge] 写入 ${outPath}：${merged.trim().split("\n").length} 条`);
    return 0;
  } catch (error) {
    console.error(`[sums-merge] ${error.message}`);
    return 1;
  }
}

if (process.argv[1] && import.meta.url.endsWith(path.basename(process.argv[1]))) {
  process.exitCode = main(process.argv.slice(2));
}