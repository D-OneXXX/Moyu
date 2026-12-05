import { strict as assert } from "node:assert";
import { test } from "node:test";
import {
  BRAND_DISPLAY_NAME,
  LOCALES,
  RELEASE_ANCHORS,
  collectReleaseSurfaceViolations,
} from "../scripts/release-surface.mjs";

/**
 * static:release-surface 守卫的负向测试。
 *
 * 守卫的价值在于「漂移时必须失败」：这里逐条注入漂移样本，确认它真的会
 * 拦下来，而不是永远返回通过。
 */
function localeTable(overrides = {}) {
  const table = {
    "app.title": `${BRAND_DISPLAY_NAME} · Library`,
    "nav.brand": `${BRAND_DISPLAY_NAME} library`,
    ...overrides,
  };
  const messages = {};
  for (const locale of LOCALES) messages[locale] = { ...table };
  return messages;
}

function tauriConfig(overrides = {}) {
  return {
    productName: RELEASE_ANCHORS.productName,
    identifier: RELEASE_ANCHORS.identifier,
    mainBinaryName: RELEASE_ANCHORS.mainBinaryName,
    app: { windows: [{ title: BRAND_DISPLAY_NAME }] },
    plugins: {
      updater: {
        endpoints: ["https://github.com/D-OneXXX/Moyu/releases/latest/download/latest.json"],
      },
    },
    ...overrides,
  };
}

function platformConfigs(macosOverrides = {}) {
  return {
    "src-tauri/tauri.conf.json": tauriConfig(),
    "src-tauri/tauri.linux.conf.json": {
      plugins: {
        updater: {
          endpoints: [
            "https://github.com/D-OneXXX/Moyu/releases/latest/download/latest-linux-critical.json",
          ],
        },
      },
    },
    "src-tauri/tauri.macos.conf.json": {
      bundle: {
        targets: ["dmg", "app"],
        macOS: { minimumSystemVersion: "12.0" },
        createUpdaterArtifacts: true,
        icon: ["icons/icon.icns"],
        ...macosOverrides.bundle,
      },
      plugins: {
        updater: {
          endpoints: [
            "https://github.com/D-OneXXX/Moyu/releases/latest/download/latest-macos.json",
          ],
        },
      },
    },
  };
}

test("a consistent surface passes the guard", () => {
  const violations = collectReleaseSurfaceViolations({
    localeMessages: localeTable(),
    tauriConfig: tauriConfig(),
    platformConfigs: platformConfigs(),
  });
  assert.deepEqual(violations, []);
});

test("a drifted upgrade identity is rejected", () => {
  const violations = collectReleaseSurfaceViolations({
    localeMessages: localeTable(),
    tauriConfig: tauriConfig({ productName: "MoyuReader" }),
    platformConfigs: platformConfigs(),
  });
  assert.equal(violations.length, 1);
  assert.match(violations[0], /productName/);
});

test("a drifted window title is rejected", () => {
  const violations = collectReleaseSurfaceViolations({
    localeMessages: localeTable(),
    tauriConfig: tauriConfig({
      app: { windows: [{ title: "MangaReader" }] },
    }),
    platformConfigs: platformConfigs(),
  });
  assert.equal(violations.length, 1);
  assert.match(violations[0], /title/);
});

test("a locale that drops the brand name is rejected", () => {
  const messages = localeTable();
  messages.ko["nav.brand"] = "서재";
  const violations = collectReleaseSurfaceViolations({
    localeMessages: messages,
    tauriConfig: tauriConfig(),
    platformConfigs: platformConfigs(),
  });
  assert.equal(violations.length, 1);
  assert.match(violations[0], /ko/);
  assert.match(violations[0], /nav\.brand/);
});

test("a locale that still ships the old brand name is rejected", () => {
  const messages = localeTable();
  messages.es["app.title"] = `${BRAND_DISPLAY_NAME} · MangaReader`;
  const violations = collectReleaseSurfaceViolations({
    localeMessages: messages,
    tauriConfig: tauriConfig(),
    platformConfigs: platformConfigs(),
  });
  assert.ok(violations.length >= 1);
  assert.match(violations[0], /MangaReader/);
});

test("a missing locale is rejected", () => {
  const messages = localeTable();
  delete messages.ja;
  const violations = collectReleaseSurfaceViolations({
    localeMessages: messages,
    tauriConfig: tauriConfig(),
    platformConfigs: platformConfigs(),
  });
  assert.equal(violations.length, 1);
  assert.match(violations[0], /ja/);
});
test("a macOS overlay with a drifted bundle target is rejected", () => {
  const violations = collectReleaseSurfaceViolations({
    localeMessages: localeTable(),
    tauriConfig: tauriConfig(),
    platformConfigs: platformConfigs({ bundle: { targets: ["app"] } }),
  });
  assert.ok(violations.length >= 1);
  assert.match(violations[0], /bundle\.targets/);
});

test("an old repository endpoint in any platform overlay is rejected", () => {
  const configs = platformConfigs();
  configs["src-tauri/tauri.macos.conf.json"] = {
    ...configs["src-tauri/tauri.macos.conf.json"],
    plugins: {
      updater: {
        endpoints: ["https://github.com/D-OneXXX/MR/releases/latest/download/latest-macos.json"],
      },
    },
  };
  const violations = collectReleaseSurfaceViolations({
    localeMessages: localeTable(),
    tauriConfig: tauriConfig(),
    platformConfigs: configs,
  });
  assert.ok(violations.length >= 1);
  assert.match(violations.join("\n"), /D-OneXXX\/MR/);
});