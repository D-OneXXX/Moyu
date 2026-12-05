/**
 * Reader display helpers: page-only eye-protection filter and navigation
 * direction. Kept pure so the DOM-free behavior can be unit tested.
 */

export type ReaderFilterPreset = "default" | "warm" | "night";

export const BRIGHTNESS_MIN = 70;
export const BRIGHTNESS_MAX = 120;
export const CONTRAST_MIN = 85;
export const CONTRAST_MAX = 125;

const PRESETS: Record<
  ReaderFilterPreset,
  { brightness: number; contrast: number; extra: string[] }
> = {
  default: { brightness: 1, contrast: 1, extra: [] },
  warm: {
    brightness: 1.02,
    contrast: 0.98,
    extra: ["sepia(0.18)", "saturate(0.92)"],
  },
  night: { brightness: 0.82, contrast: 1.06, extra: [] },
};

function clamp(value: number, min: number, max: number, fallback: number): number {
  if (!Number.isFinite(value)) return fallback;
  return Math.max(min, Math.min(max, value));
}

function trim(value: number): string {
  return value.toFixed(3).replace(/0+$/, "").replace(/\.$/, "");
}

/** Build a CSS `filter` value that only targets page artwork, never chrome. */
export function readerFilterCss(
  preset: ReaderFilterPreset,
  brightness: number,
  contrast: number,
): string {
  const base = PRESETS[preset] ?? PRESETS.default;
  const brightnessFactor =
    base.brightness * (clamp(brightness, BRIGHTNESS_MIN, BRIGHTNESS_MAX, 100) / 100);
  const contrastFactor =
    base.contrast * (clamp(contrast, CONTRAST_MIN, CONTRAST_MAX, 100) / 100);
  const parts: string[] = [];
  if (Math.abs(brightnessFactor - 1) > 0.0005) {
    parts.push(`brightness(${trim(brightnessFactor)})`);
  }
  if (Math.abs(contrastFactor - 1) > 0.0005) {
    parts.push(`contrast(${trim(contrastFactor)})`);
  }
  parts.push(...base.extra);
  return parts.length > 0 ? parts.join(" ") : "none";
}

/** +1 = forward page, -1 = previous page. */
export function navStep(forward: boolean, invert: boolean): 1 | -1 {
  return forward !== invert ? 1 : -1;
}

interface WheelTurnInput {
  deltaY: number;
  zoom: number;
  canScrollVertically: boolean;
  invert: boolean;
  lastTurnAt: number;
  now: number;
}

/**
 * Decide whether a plain wheel event turns a page.
 *
 * - tiny trackpad jitter is ignored;
 * - while zoomed and vertically scrollable, the wheel pans the artwork first;
 * - one page turn per 250 ms so inertia cannot skip several pages.
 */
export function wheelPageStep(input: WheelTurnInput): 1 | -1 | 0 {
  if (Math.abs(input.deltaY) < 12) return 0;
  if (input.zoom > 1 && input.canScrollVertically) return 0;
  if (input.now - input.lastTurnAt < 250) return 0;
  return navStep(input.deltaY > 0, input.invert);
}