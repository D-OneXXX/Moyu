import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import {
  buildRcRecord,
  sha256File,
  validateRcRecord,
} from "./rc-record.mjs";
import {
  mergeUpdaterManifest,
} from "./merge-updater-manifest.mjs";
import { mergeSumLines } from "./merge-sha256sums.mjs";
import { verifyUnifiedRelease } from "./verify-unified-release.mjs";

const COMMIT = "a".repeat(40);

function tempDir(tag) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `mr-unified-${tag}-`));
  return dir;
}

function write(file, content) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, content);
  return file;
}

test("同一 vX.Y.Z 标签可按显式 channel 构造三端 RC 记录", () => {
  for (const [channel, platform] of [
    ["windows", "windows-x86_64"],
    ["linux-critical", "linux-x86_64"],
    ["macos", "darwin-universal"],
  ]) {
    const record = buildRcRecord({
      tag: "v1.0.0",
      commit: COMMIT,
      channel,
      platform,
      qa: { workflow: "qa-full", runId: "1", buildCommit: COMMIT },
      artifacts: [{ name: `${channel}.bin`, sha256: "b".repeat(64), size: 1 }],
    });
    assert.equal(record.channel, channel);
    assert.equal(record.platform, platform);
    assert.equal(validateRcRecord(record).length, 0, `${channel} 记录应合法`);
  }
});

test("latest.json 合并保留另一平台条目", () => {
  const dir = tempDir("manifest");
  try {
    const dmg = write(path.join(dir, "Moyu_1.0.0_aarch64.app.tar.gz"), "arm");
    write(`${dmg}.sig`, "arm-signature");
    const exe = write(path.join(dir, "Moyu_1.0.0_x64-setup.exe"), "win");
    write(`${exe}.sig`, "win-signature");
    const existing = {
      version: "1.0.0",
      notes: "keep me",
      pub_date: "2026-01-01T00:00:00.000Z",
      platforms: {
        "darwin-aarch64": {
          signature: "arm-signature",
          url: "https://github.com/D-OneXXX/Moyu/releases/download/v1.0.0/arm",
        },
      },
    };
    const merged = mergeUpdaterManifest(
      existing,
      {
        version: "1.0.0",
        platforms: [
          {
            name: "windows-x86_64",
            artifact: exe,
            url: "https://github.com/D-OneXXX/Moyu/releases/download/v1.0.0/win",
          },
        ],
      },
      (artifact) => fs.readFileSync(`${artifact}.sig`, "utf8"),
    );
    assert.deepEqual(Object.keys(merged.platforms).sort(), [
      "darwin-aarch64",
      "windows-x86_64",
    ]);
    assert.equal(merged.notes, "keep me");
    assert.equal(merged.platforms["windows-x86_64"].signature, "win-signature");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("SHA256SUMS 合并按文件名去重并排序", () => {
  const merged = mergeSumLines(
    `${"1".repeat(64)}  b.exe\n${"2".repeat(64)}  a.deb\n`,
    new Map([
      ["b.exe", "3".repeat(64)],
      ["c.dmg", "4".repeat(64)],
    ]),
  );
  assert.equal(
    merged,
    `${"2".repeat(64)}  a.deb\n${"3".repeat(64)}  b.exe\n${"4".repeat(64)}  c.dmg\n`,
  );
});

test("统一发布校验：三端记录、清单与校验和齐全时通过", () => {
  const dir = tempDir("assets");
  try {
    const files = {
      "Moyu_1.0.0_x64-setup.exe": "win-exe",
      "Moyu_1.0.0_x64-setup.exe.sig": "win-signature",
      "Moyu_1.0.0_amd64.deb": "linux-deb",
      "Moyu_1.0.0_amd64.rpm": "linux-rpm",
      "Moyu_1.0.0_amd64.AppImage": "linux-appimage",
      "Moyu_1.0.0_amd64.AppImage.sig": "linux-signature",
      "Moyu_1.0.0_aarch64.dmg": "mac-dmg-arm",
      "Moyu_1.0.0_aarch64.app.tar.gz": "mac-app-arm",
      "Moyu_1.0.0_aarch64.app.tar.gz.sig": "mac-signature-arm",
      "Moyu_1.0.0_x86_64.dmg": "mac-dmg-x64",
      "Moyu_1.0.0_x86_64.app.tar.gz": "mac-app-x64",
      "Moyu_1.0.0_x86_64.app.tar.gz.sig": "mac-signature-x64",
    };
    for (const [name, content] of Object.entries(files)) write(path.join(dir, name), content);

    const windows = ["Moyu_1.0.0_x64-setup.exe", "Moyu_1.0.0_x64-setup.exe.sig"];
    const linux = [
      "Moyu_1.0.0_amd64.deb",
      "Moyu_1.0.0_amd64.rpm",
      "Moyu_1.0.0_amd64.AppImage",
      "Moyu_1.0.0_amd64.AppImage.sig",
    ];
    const macos = [
      "Moyu_1.0.0_aarch64.dmg",
      "Moyu_1.0.0_aarch64.app.tar.gz",
      "Moyu_1.0.0_aarch64.app.tar.gz.sig",
      "Moyu_1.0.0_x86_64.dmg",
      "Moyu_1.0.0_x86_64.app.tar.gz",
      "Moyu_1.0.0_x86_64.app.tar.gz.sig",
    ];
    const artifacts = (names) =>
      names.map((name) => ({
        name,
        sha256: sha256File(path.join(dir, name)),
        size: fs.statSync(path.join(dir, name)).size,
      }));

    for (const [file, channel, platform, names] of [
      ["rc-record.json", "windows", "windows-x86_64", windows],
      ["rc-record-linux.json", "linux-critical", "linux-x86_64", linux],
      ["rc-record-macos.json", "macos", "darwin-universal", macos],
    ]) {
      const record = buildRcRecord({
        tag: "v1.0.0",
        commit: COMMIT,
        channel,
        platform,
        qa: { workflow: "qa-full", runId: "1", buildCommit: COMMIT },
        artifacts: artifacts(names),
      });
      write(path.join(dir, file), JSON.stringify(record, null, 2));
    }

    const base = "https://github.com/D-OneXXX/Moyu/releases/download/v1.0.0";
    write(
      path.join(dir, "latest.json"),
      JSON.stringify({
        version: "1.0.0",
        pub_date: "2026-12-05T00:00:00.000Z",
        platforms: {
          "windows-x86_64": {
            signature: "win-signature",
            url: `${base}/Moyu_1.0.0_x64-setup.exe`,
          },
          "darwin-aarch64": {
            signature: "mac-signature-arm",
            url: `${base}/Moyu_1.0.0_aarch64.app.tar.gz`,
          },
          "darwin-x86_64": {
            signature: "mac-signature-x64",
            url: `${base}/Moyu_1.0.0_x86_64.app.tar.gz`,
          },
        },
      }),
    );
    write(
      path.join(dir, "latest-linux-critical.json"),
      JSON.stringify({
        version: "1.0.0",
        pub_date: "2026-12-05T00:00:00.000Z",
        platforms: {
          "linux-x86_64": {
            signature: "linux-signature",
            url: `${base}/Moyu_1.0.0_amd64.AppImage`,
          },
        },
      }),
    );
    const installers = Object.keys(files).filter((name) => /\.(exe|deb|rpm|AppImage|dmg|app\.tar\.gz)$/.test(name));
    write(
      path.join(dir, "SHA256SUMS.txt"),
      installers
        .sort()
        .map((name) => `${sha256File(path.join(dir, name))}  ${name}`)
        .join("\n") + "\n",
    );

    assert.deepEqual(
      verifyUnifiedRelease({
        assetsDir: dir,
        tag: "v1.0.0",
        commit: COMMIT,
        version: "1.0.0",
      }),
      [],
    );

    // 篡改任一安装包必须失败。
    fs.appendFileSync(path.join(dir, "Moyu_1.0.0_amd64.deb"), "tampered");
    const problems = verifyUnifiedRelease({
      assetsDir: dir,
      tag: "v1.0.0",
      commit: COMMIT,
      version: "1.0.0",
    });
    assert.ok(problems.some((problem) => problem.includes("Moyu_1.0.0_amd64.deb")));
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});