#!/usr/bin/env node
/**
 * 单一 `vX.Y.Z` Release 的三端完整性校验。
 *
 * 三端候选把资产聚合到同一个 Draft：
 * - `rc-record.json`（Windows）、`rc-record-linux.json`、`rc-record-macos.json`
 * - `latest.json`（Windows + macOS 的平台键合并）
 * - `latest-linux-critical.json`
 * - 合并后的 `SHA256SUMS.txt`
 *
 * 本脚本确认三份记录齐全、每个制品的 SHA-256 与记录一致、三端更新清单
 * 覆盖所有平台、清单签名与资产签名一致、校验和覆盖全部安装包。它只读，
 * 不联网、不修改 Release。
 */
import fs from "node:fs";
import path from "node:path";
import { sha256File, validateRcRecord } from "./rc-record.mjs";
import { INSTALLER_PATTERN, parseSumLines } from "./merge-sha256sums.mjs";
import { verifyUpdaterManifest } from "../verify-updater-manifest.mjs";

export const UNIFIED_RECORDS = {
  windows: "rc-record.json",
  "linux-critical": "rc-record-linux.json",
  macos: "rc-record-macos.json",
};

const PLATFORM_REQUIREMENTS = {
  "latest.json": ["windows-x86_64", "darwin-aarch64", "darwin-x86_64"],
  "latest-linux-critical.json": ["linux-x86_64"],
};

function recordProblems(record, expected) {
  const problems = validateRcRecord(record);
  if (record.tag !== expected.tag) problems.push(`记录 tag=${record.tag} 与 ${expected.tag} 不一致`);
  if (record.commit !== expected.commit) problems.push(`记录 commit 与候选提交不一致`);
  if (record.version !== expected.version) problems.push(`记录 version 与 ${expected.version} 不一致`);
  return problems;
}

function installerNames(dir) {
  return fs
    .readdirSync(dir)
    .filter((name) => INSTALLER_PATTERN.test(name) && fs.statSync(path.join(dir, name)).isFile());
}

/**
 * @param {{assetsDir: string, tag: string, commit: string, version: string, repo?: string}} input
 * @returns {string[]} 问题列表；空数组表示通过
 */
export function verifyUnifiedRelease({ assetsDir, tag, commit, version, repo = "D-OneXXX/Moyu" }) {
  const problems = [];
  const assets = new Set(fs.readdirSync(assetsDir));
  const records = new Map();
  for (const [channel, file] of Object.entries(UNIFIED_RECORDS)) {
    if (!assets.has(file)) {
      problems.push(`缺少 ${channel} 通道的 RC 记录：${file}`);
      continue;
    }
    let record;
    try {
      record = JSON.parse(fs.readFileSync(path.join(assetsDir, file), "utf8"));
    } catch (error) {
      problems.push(`${file} 不是合法 JSON：${error.message}`);
      continue;
    }
    if (record.channel !== channel) {
      problems.push(`${file} 的 channel=${record.channel}，期望 ${channel}`);
      continue;
    }
    problems.push(...recordProblems(record, { tag, commit, version }));
    records.set(channel, record);
    for (const item of record.artifacts || []) {
      const filePath = path.join(assetsDir, item.name);
      if (!fs.existsSync(filePath)) {
        problems.push(`${channel} 记录中的制品缺失：${item.name}`);
      } else if (sha256File(filePath) !== item.sha256) {
        problems.push(`${channel} 记录中的制品摘要不一致：${item.name}`);
      }
    }
  }
  if (records.size !== Object.keys(UNIFIED_RECORDS).length) return problems;

  // 三份记录必须覆盖目录里的全部安装包，防止某端忘记上传记录。
  const recorded = new Set(
    [...records.values()].flatMap((record) =>
      (record.artifacts || []).map((item) => item.name),
    ),
  );
  for (const name of installerNames(assetsDir)) {
    if (!recorded.has(name)) problems.push(`安装包未登记进任何 RC 记录：${name}`);
    // 只有 updater 实际下载的制品需要 minisign 签名；deb/rpm/dmg 走系统
    // 安装器或拖拽安装，没有独立的 .sig。
    if (/\.(exe|AppImage|app\.tar\.gz)$/.test(name) && !assets.has(`${name}.sig`)) {
      problems.push(`安装包缺少签名：${name}.sig`);
    }
  }

  for (const [manifestName, required] of Object.entries(PLATFORM_REQUIREMENTS)) {
    const manifestPath = path.join(assetsDir, manifestName);
    if (!fs.existsSync(manifestPath)) {
      problems.push(`缺少更新清单：${manifestName}`);
      continue;
    }
    let manifest;
    try {
      manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
    } catch (error) {
      problems.push(`${manifestName} 不是合法 JSON：${error.message}`);
      continue;
    }
    problems.push(
      ...verifyUpdaterManifest(manifest, {
        expectVersion: version,
        requirePlatform: required[0],
      }).map((problem) => `${manifestName}: ${problem}`),
    );
    for (const platform of required) {
      const entry = manifest.platforms?.[platform];
      if (!entry) {
        problems.push(`${manifestName} 缺少平台 ${platform}`);
        continue;
      }
      let name;
      try {
        name = decodeURIComponent(new URL(entry.url).pathname.split("/").pop());
      } catch {
        problems.push(`${manifestName} 的 ${platform} URL 非法`);
        continue;
      }
      if (!entry.url.includes(`/${repo}/releases/download/${tag}/`)) {
        problems.push(`${manifestName} 的 ${platform} URL 未指向 ${tag}`);
      }
      if (!assets.has(name)) {
        problems.push(`${manifestName} 的 ${platform} 指向不存在的资产：${name}`);
        continue;
      }
      const sigPath = path.join(assetsDir, `${name}.sig`);
      if (!fs.existsSync(sigPath)) {
        problems.push(`${manifestName} 的 ${platform} 缺少资产签名：${name}.sig`);
      } else if (entry.signature.trim() !== fs.readFileSync(sigPath, "utf8").trim()) {
        problems.push(`${manifestName} 的 ${platform} 签名与资产签名不一致`);
      }
    }
  }

  const sumsPath = path.join(assetsDir, "SHA256SUMS.txt");
  if (!fs.existsSync(sumsPath)) {
    problems.push("缺少 SHA256SUMS.txt");
  } else {
    const sums = parseSumLines(fs.readFileSync(sumsPath, "utf8"));
    const installers = installerNames(assetsDir);
    for (const name of installers) {
      if (!sums.has(name)) problems.push(`SHA256SUMS.txt 未覆盖安装包：${name}`);
      else if (sums.get(name) !== sha256File(path.join(assetsDir, name))) {
        problems.push(`SHA256SUMS.txt 摘要不匹配：${name}`);
      }
    }
    for (const name of sums.keys()) {
      if (!installers.includes(name)) {
        problems.push(`SHA256SUMS.txt 引用了非安装包或不存在的文件：${name}`);
      }
    }
  }

  return problems;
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
  for (const key of ["assets-dir", "tag", "commit", "version"]) {
    if (!args[key]) {
      console.error(`[unified-verify] 缺少 --${key}`);
      return 2;
    }
  }
  try {
    const problems = verifyUnifiedRelease({
      assetsDir: args["assets-dir"],
      tag: args.tag,
      commit: args.commit,
      version: args.version,
      repo: args.repo,
    });
    if (problems.length > 0) {
      for (const problem of problems) console.error(`[unified-verify] ${problem}`);
      return 1;
    }
    console.log(`[unified-verify] OK ${args.tag}：三端记录、清单与校验和一致`);
    return 0;
  } catch (error) {
    console.error(`[unified-verify] ${error.message}`);
    return 1;
  }
}

if (process.argv[1] && import.meta.url.endsWith(path.basename(process.argv[1]))) {
  process.exitCode = main(process.argv.slice(2));
}