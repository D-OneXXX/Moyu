#!/usr/bin/env node
/**
 * 生成 macOS 更新清单 `latest-macos.json`。
 *
 * 一次 macOS 发布包含 Apple Silicon 与 Intel 两套 `.app.tar.gz`（Tauri 的
 * updater 产物）。清单的两个平台键必须分别指向对应架构的归档，并内嵌该
 * 归档的 minisign 签名；任一缺失都失败关闭，避免把未签名的更新写进端点。
 *
 * 用法：
 *   node scripts/make-macos-manifest.mjs \
 *     --dir candidate --version 1.0.0 --tag v1.0.0-macos \
 *     --repo D-OneXXX/Moyu --out candidate/latest-macos.json
 */
import fs from "node:fs";
import path from "node:path";

const ARCHES = [
  { key: "darwin-aarch64", slug: "aarch64" },
  { key: "darwin-x86_64", slug: "x86_64" },
];

export function findArchive(files, slug) {
  const matches = files.filter((name) => name.endsWith(".app.tar.gz") && name.includes(slug));
  if (matches.length !== 1) {
    throw new Error(`平台 ${slug} 的 .app.tar.gz 必须恰好一个（实际 ${matches.length}）`);
  }
  return matches[0];
}

export function buildMacosManifest({ files, version, tag, repo, pubDate }) {
  const platforms = {};
  for (const { key, slug } of ARCHES) {
    const archive = findArchive(files, slug);
    const signatureFile = `${archive}.sig`;
    if (!files.includes(signatureFile)) {
      throw new Error(`缺少签名文件：${signatureFile}`);
    }
    const signature = fs.readFileSync(signatureFile, "utf8").trim();
    if (!signature) throw new Error(`签名文件为空：${signatureFile}`);
    platforms[key] = {
      signature,
      url: `https://github.com/${repo}/releases/download/${tag}/${archive}`,
    };
  }
  return {
    version,
    pub_date: pubDate,
    platforms,
  };
}

function parseArgs(argv) {
  const args = {};
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (!arg.startsWith("--")) continue;
    const key = arg.slice(2);
    const next = argv[index + 1];
    if (next === undefined || next.startsWith("--")) args[key] = true;
    else {
      args[key] = next;
      index += 1;
    }
  }
  return args;
}

function main(argv) {
  const args = parseArgs(argv);
  for (const key of ["dir", "version", "tag", "repo", "out"]) {
    if (!args[key]) {
      console.error(`[macos-manifest] 缺少参数 --${key}`);
      return 2;
    }
  }
  try {
    const files = fs.readdirSync(args.dir);
    const manifest = buildMacosManifest({
      files,
      version: args.version,
      tag: args.tag,
      repo: args.repo,
      pubDate: new Date().toISOString(),
    });
    fs.writeFileSync(args.out, `${JSON.stringify(manifest, null, 2)}\n`);
    console.log(`[macos-manifest] 写入 ${args.out}: ${Object.keys(manifest.platforms).join(", ")}`);
    return 0;
  } catch (error) {
    console.error(`[macos-manifest] ${error.message}`);
    return 1;
  }
}

if (process.argv[1] && import.meta.url.endsWith(path.basename(process.argv[1]))) {
  process.exitCode = main(process.argv.slice(2));
}