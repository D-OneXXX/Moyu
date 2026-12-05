// 阅读器画面滤镜 / 方向反转 / 滚轮防误触的纯函数回归。
// 运行：node --experimental-strip-types --test tests/reader-display.test.mjs
import test from "node:test";
import assert from "node:assert/strict";
import {
  navStep,
  readerFilterCss,
  wheelPageStep,
} from "../src/components/Reader/display.ts";

test("原色 + 默认滑杆不生成 CSS filter", () => {
  assert.equal(readerFilterCss("default", 100, 100), "none");
});

test("暖纸护眼叠加 sepia/saturate", () => {
  assert.equal(
    readerFilterCss("warm", 100, 100),
    "brightness(1.02) contrast(0.98) sepia(0.18) saturate(0.92)",
  );
});

test("夜间柔光压暗并略提对比度", () => {
  assert.equal(
    readerFilterCss("night", 100, 100),
    "brightness(0.82) contrast(1.06)",
  );
});

test("滑杆越界被钳制到 70–120 / 85–125", () => {
  assert.equal(readerFilterCss("default", 500, 10), "brightness(1.2) contrast(0.85)");
  assert.equal(readerFilterCss("default", 0, 500), "brightness(0.7) contrast(1.25)");
});

test("方向反转只翻转前进/后退符号", () => {
  assert.equal(navStep(true, false), 1);
  assert.equal(navStep(false, false), -1);
  assert.equal(navStep(true, true), -1);
  assert.equal(navStep(false, true), 1);
});

test("滚轮翻页过滤抖动、缩放滚动与惯性连翻", () => {
  const base = {
    deltaY: 120,
    zoom: 1,
    canScrollVertically: false,
    invert: false,
    lastTurnAt: 0,
    now: 1000,
  };
  assert.equal(wheelPageStep(base), 1);
  assert.equal(wheelPageStep({ ...base, deltaY: -120 }), -1);
  assert.equal(wheelPageStep({ ...base, invert: true }), -1);
  assert.equal(wheelPageStep({ ...base, deltaY: 4 }), 0, "微小抖动不翻页");
  assert.equal(
    wheelPageStep({ ...base, zoom: 2, canScrollVertically: true }),
    0,
    "放大且有纵向余量时优先滚动画面",
  );
  assert.equal(
    wheelPageStep({ ...base, lastTurnAt: 900 }),
    0,
    "250ms 内不连续翻页",
  );
});
test("损坏的亮度/对比度偏好回落到 100，而不是最亮/最高对比", () => {
  assert.equal(
    readerFilterCss("default", Number.NaN, Number.POSITIVE_INFINITY),
    "none",
  );
  assert.equal(
    readerFilterCss("warm", Number.NaN, Number.NEGATIVE_INFINITY),
    "brightness(1.02) contrast(0.98) sepia(0.18) saturate(0.92)",
  );
});
