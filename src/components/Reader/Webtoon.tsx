import {
  memo,
  useCallback,
  useEffect,
  useImperativeHandle,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  api,
  WEBTOON_TILE_H,
  type BookInfo,
  type PageDim,
} from "../../lib/tauri";
import { webtoonTileCount } from "../../lib/webtoonGeometry";
import {
  centerAnchor,
  pageIndexAt,
  reflowScrollTop,
  shouldCorrectPageDims,
} from "../../lib/webtoonGeometry";
import ErrorState from "../ErrorState";
import PixelPet from "../PixelPet";
import { useI18n } from "@/i18n";
import { localizeBackendError } from "@/features/errors/localize";
import { useGlobalShortcuts } from "@/features/shortcuts/useGlobalShortcuts";
import { isAppVisible, useAppVisible } from "@/features/performance/visibility";

export interface WebtoonHandle {
  scrollToPct: (pct: number) => void;
  scrollToPage: (page: number) => void;
  scrollByViewport: (screens: number) => void;
  /** 最新滚动位置（卸载落快照用，避免 400ms 节流窗口丢失）。 */
  getProgress: () => { pct: number; page: number };
}

interface Props {
  book: BookInfo;
  /** 进入条漫时所在的页码（用于分页→条漫的位置衔接）。 */
  startPage: number;
  /** 恢复的滚动百分比（-1 = 无从条漫记录恢复，走 startPage）。 */
  restorePct: number;
  /** 条漫阅读宽度（视口宽度的百分比，50..150）。 */
  widthPct: number;
  /** 反转键盘/滚轮滚动方向（习惯向上滚到下一页的用户）。 */
  invertNav?: boolean;
  /** 宽度变更（Ctrl+滚轮 / 双指捏合 / 设置滑杆）。 */
  onWidthChange: (pct: number) => void;
  /** 滚动进度提交（组件内 400ms 节流 + 卸载时立即）。 */
  onProgress: (pct: number, page: number, persist?: boolean) => void;
  /** 单击画面（非拖动）切换控制条。 */
  onTap: () => void;
  /** 滚动开始（HUD 立即隐藏用；内部 150ms 节流，不影响进度节流）。 */
  onScrollStart?: () => void;
  /** React 19：ref 作为普通 prop 透传。 */
  ref?: React.Ref<WebtoonHandle>;
}

interface PageLayout {
  dispH: number; // CSS 高度（宽 = 内容宽）
  /**
   * 该**逻辑页**内部被切成多少片（与后端 `webtoon_tile_count` 同公式）。
   * 切片号只用于渲染取图（`get_webtoon_tile(P, tile)`），**不是页码**：
   * `layout.pages` 的下标 P 才是阅读进度/scrubber/SQLite 的唯一页标识。
   */
  tiles: number;
  start: number; // CSS 顶部偏移（页级前缀和）
}

interface StripLayout {
  /** 长度严格等于书的逻辑页数（`get_webtoon_layout` 每页一项）。 */
  pages: PageLayout[];
  total: number;
  contentWidth: number;
}

/** 挂载/请求窗口：视口上方 2 屏 ~ 下方 3 屏。 */
const MOUNT_BACK_SCREENS = 2;
const MOUNT_AHEAD_SCREENS = 3;
/** 已解码数据保留窗口：视口上下各 5 屏。 */
const KEEP_SCREENS = 5;
/** 进度提交节流（沿用旧行为）。 */
const PROGRESS_COMMIT_MS = 400;
/** 预解码超时：超时也提交（宁可闪一下也不让页面卡死在空白）。 */
// 巨图 dataURL 在低配机/负载高时解码可能超过 2s；超时不是错误，
// 仍允许插入让浏览器继续解码，只有显式 onerror 才进入失败态。
const DECODE_TIMEOUT_MS = 8000;
/** 后台预切：本地近前 3 页最优先，向前最多扫 10 页；在线源收紧。 */
const PREFETCH_NEAR = 3;
const PREFETCH_SWEEP = 10;
/** 预切等滚动窗口稳定后再开始，避免每个中间窗口都占用后端串行物化。 */
const PREFETCH_IDLE_MS = 300;
/** 尺寸兜底：宽高缺失时使用上一张有效页比例，否则 1:2.5。 */
const FALLBACK_RATIO = 2.5;
const MIN_WIDTH_PCT = 50;
const MAX_WIDTH_PCT = 150;

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

const clamp = (v: number, lo: number, hi: number) =>
  Math.max(lo, Math.min(hi, v));

/**
 * 页内切片边界取整：相邻切片共享同一条整数像素线，
 * 避免小数 top/height 被浏览器分别舍入后出现 1px 交替缝隙。
 *
 * 与后端 `TilePlan::build` 的 `mul_round(j, dispH, tiles)` 同构
 * （floor((x + n/2) / n) 与正数 `Math.round(x / n)` 等价），
 * 差异只在于这里用的是 CSS 显示高、后端用的是设备像素显示高。
 */
function tileTopAt(p: PageLayout, tile: number): number {
  return p.start + Math.round((tile * p.dispH) / p.tiles);
}
function tileHeightAt(p: PageLayout, tile: number): number {
  return tileTopAt(p, tile + 1) - tileTopAt(p, tile);
}

/** 先让浏览器解码 dataURL，再进 React 状态，避免插入时白闪。
 *  解码失败/超时必须返回 false，让调用方进入失败态并提供重试入口，
 *  不能把空白图当成成功插入。 */
function predecode(
  src: string,
  timeoutMs = DECODE_TIMEOUT_MS,
): Promise<boolean> {
  return new Promise((resolve) => {
    const img = new Image();
    let settled = false;
    let timer = 0;
    const done = (ok: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      img.onload = null;
      img.onerror = null;
      resolve(ok);
    };
    timer = window.setTimeout(() => done(true), timeoutMs);
    img.onload = () => {
      if (typeof img.decode === "function") {
        img.decode().then(() => done(true), () => done(false));
      } else {
        done(true);
      }
    };
    img.onerror = () => done(false);
    img.src = src;
  });
}

/**
 * 条漫视图（整话纵向连滚）：
 * - 布局 = get_webtoon_layout 的源尺寸 → 固定高度占位（fit-width），切片数与后端同公式；
 * - 虚拟化：总高由绝对定位占位撑起；只为视口 [-2, +3] 屏内的切片创建 DOM，
 *   已解码数据保留在视口 ±5 屏，滚出即释放；100+ 页章节不会产生全量节点；
 * - 切片由后端按显示宽度降采样解码后均分（≤2048px/片），整张长图永不进浏览器；
 * - 进度/当前页 = 视口中心，页级前缀高度 + 二分查找；
 * - 宽度 50%..150%：Ctrl/Cmd+滚轮与双指捏合可调，宽度变化时保持视口中心页与页内比例；
 * - 恢复：条漫记录优先，否则用进入时的页码。
 */
const WebtoonView = memo(function WebtoonView({
  book,
  startPage,
  restorePct,
  widthPct,
  invertNav = false,
  onWidthChange,
  onProgress,
  onTap,
  onScrollStart,
  ref,
}: Props) {
  const { t } = useI18n();
  // 主窗最小化/隐藏：暂停预取与尺寸重算，恢复可见后补一次。
  const appVisible = useAppVisible();
  const [dims, setDims] = useState<PageDim[] | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [tiles, setTiles] = useState<Record<string, string>>({});
  const [failed, setFailed] = useState<Record<string, true>>({});
  const [viewport, setViewport] = useState({ w: 0, h: 0 });
  // 渲染窗口（绝对像素，向下取整/向上取整到 64px，减少滚动期重渲染）。
  const [win, setWin] = useState({ lo: 0, hi: 0 });
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const requestedRef = useRef<Set<string>>(new Set());
  const restoreDone = useRef(false);
  const rafRef = useRef(0);
  const progressTimer = useRef(0);
  const scrollNotifyRef = useRef(0);
  const lastProgress = useRef({ pct: 0, page: startPage });
  // 视口中心锚点（页 + 页内比例），宽度/视口变化后按新布局还原。
  const anchorRef = useRef({ page: startPage, frac: 0 });
  // 顶/底边缘：宽度变化时保持贴边，不因中心锚点被钳制而回弹。
  const edgeRef = useRef({ top: true, bottom: false });
  // 上一次同步时的布局 / 滚动位置：宽度变化时用它从当前 scrollTop 重算旧锚点。
  const measuredRef = useRef<{
    layout: StripLayout | null;
    top: number;
    vh: number;
  }>({ layout: null, top: 0, vh: 0 });
  const layoutSigRef = useRef({ cw: 0, vh: 0 });
  const tapRef = useRef({ x: 0, y: 0, t: 0, id: -1 });
  const pointersRef = useRef(new Map<number, { x: number; y: number }>());
  const pinchRef = useRef({ dist: 0, width: 100 });
  // 后台预切：已完成物化的页 + 代际（book/W 变化时让旧循环退出）。
  const doneRef = useRef<Set<number>>(new Set());
  const prefetchGen = useRef(0);
  // 请求代际：换书/换渲染宽/卸载后，旧请求结果一律丢弃。
  const requestGen = useRef(0);
  // 滚动请求队列：只保留最新视口，空闲 120ms 后开泵；最多 4 个在途，
  // 避免快速滚动时把几十个过期窗口排在前后端串行队列里。
  const queueRef = useRef<
    Array<{ i: number; tile: number; key: string; epoch: number }>
  >([]);
  const queueEpoch = useRef(0);
  const inflightRef = useRef(0);
  const pumpTimer = useRef(0);
  const tilesRef = useRef<Record<string, string>>({});
  const failedRef = useRef<Record<string, true>>({});

  // 程序化滚动（恢复/跳页/宽度锚定）产生的 scroll 事件不要重复提交进度。
  const programmaticScroll = useRef(false);
  // 触底吸附只立即落库一次；离开底部后复位，避免重复 IPC。
  const bottomFlushed = useRef(false);
  // 换书/换渲染宽清空缓存后，下一次窗口同步必须强制重新请求（不能信旧 tiles 闭包）。
  const forceFetchRef = useRef(false);
  // 当前布局的保留窗口（绝对像素），预取结果超出即丢弃，避免无界缓存。
  const layoutRef = useRef<StripLayout | null>(null);
  const keepRef = useRef({ lo: -Infinity, hi: Infinity });
  // 解码尺寸纠正：每页只纠正一次。后端纠正落库后仍可能有在途切片响应
  // 携带旧布局尺寸，重复纠正会让页高在两种比例之间来回跳。
  const correctedRef = useRef<Set<number>>(new Set());
  const dimsRef = useRef<PageDim[] | null>(null);
  // 纠正前的布局 / 滚动快照：等新布局进 DOM 后按视口中心锚点还原。
  const reflowRef = useRef<{
    layout: StripLayout | null;
    top: number;
    vh: number;
  } | null>(null);

  const pct = clamp(Number.isFinite(widthPct) ? widthPct : 100, MIN_WIDTH_PCT, MAX_WIDTH_PCT);
  const widthRef = useRef(pct);
  widthRef.current = pct;

  /* ---------- 布局加载（后端有缓存，二次切换瞬时） ---------- */
  useEffect(() => {
    let alive = true;
    setDims(null);
    setErr(null);
    setWin({ lo: 0, hi: 0 });
    restoreDone.current = false;
    correctedRef.current = new Set();
    reflowRef.current = null;
    lastProgress.current = { pct: 0, page: startPage };
    anchorRef.current = { page: startPage, frac: 0 };
    api
      .getWebtoonLayout(book.id)
      .then((d) => alive && setDims(d))
      .catch((e) => {
        if (!alive) return;
        setErr(
          typeof e === "string" && e
            ? localizeBackendError(e)
            : t("reader.webtoon.unknownError"),
        );
      });
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [book.id]);

  /* ---------- 容器尺寸 ---------- */
  useEffect(() => {
    const el = scrollerRef.current;
    if (!el) return;
    const measure = () => {
      // 最小化/隐藏时跳过重算，避免静默态触发 layout + 重渲染。
      if (!isAppVisible()) return;
      const w = el.clientWidth;
      const h = el.clientHeight;
      setViewport((prev) =>
        prev.w === w && prev.h === h ? prev : { w, h },
      );
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [appVisible]);

  const vw = viewport.w;
  const dpr = Math.min(window.devicePixelRatio || 1, 3);
  // 切片渲染宽度跟随容器（设备像素，64 桶）；宽度偏好只做显示缩放，不触发重新切片。
  const W = useMemo(() => {
    const raw = Math.round((vw * dpr) / 64) * 64;
    return Math.min(2160, Math.max(320, raw)) || 640;
  }, [vw, dpr]);

  const layout = useMemo<StripLayout | null>(() => {
    if (!dims || dims.length === 0 || vw <= 0) return null;
    const contentWidth = Math.max(1, Math.round((vw * pct) / 100));
    const pages: PageLayout[] = [];
    let ratioFallback = FALLBACK_RATIO;
    let acc = 0;
    // 不变量：每次迭代对应一个**逻辑页**（dims 与后端 layout.pages 一一对应），
    // 切片数 tiles 只是该页内部的渲染细节，绝不改变页数/页序。
    for (const d of dims) {
      const valid =
        Number.isFinite(d.width) &&
        Number.isFinite(d.height) &&
        d.width > 0 &&
        d.height > 0;
      const ratio = valid ? d.height / d.width : ratioFallback;
      if (valid) ratioFallback = ratio;
      // 显示高度取整：页起点/切片边界都是整数，缩放/加载都不会产生亚像素缝。
      const dispH = Math.max(1, Math.round(ratio * contentWidth));
      // 片数只看「源尺寸 + 渲染宽」，与后端同公式；脏尺寸回落 1 片
      // （后端 webtoon_tile_count 对 0 宽/0 高同样返回 1）。
      const tiles = valid ? webtoonTileCount(d.width, d.height, W, WEBTOON_TILE_H) : 1;
      pages.push({ dispH, tiles, start: acc });
      acc += dispH;
    }
    return { pages, total: acc, contentWidth };
  }, [dims, vw, pct, W]);
  layoutRef.current = layout;
  dimsRef.current = dims;

  /* ---------- 换书 / 渲染宽变化：清空切片缓存并让旧请求失效 ---------- */
  useEffect(() => {
    requestGen.current += 1;
    prefetchGen.current += 1;
    queueEpoch.current += 1;
    queueRef.current = [];
    if (pumpTimer.current) {
      window.clearTimeout(pumpTimer.current);
      pumpTimer.current = 0;
    }
    requestedRef.current.clear();
    doneRef.current = new Set();
    forceFetchRef.current = true;
    setTiles({});
    setFailed({});
  }, [book.id, W]);

  /* ---------- 切片获取：预解码后入状态，结果按代际/窗口校验 ---------- */
  const loadTile = useCallback(
    async (
      i: number,
      tile: number,
      _epoch: number | null = null,
    ): Promise<boolean> => {
      const key = `${i}:${tile}`;
      if (requestedRef.current.has(key)) return false;
      requestedRef.current.add(key);
      const gen = requestGen.current;
      // 在途请求不按滚动代际作废：它最多占 4 个槽位，完成后若仍在保留
      // 窗口内就复用；旧队列本身已在 ensureTiles 中被整体替换。
      const stale = () => gen !== requestGen.current;
      try {
        const img = await api.getWebtoonTile(book.id, i, tile, W);
        if (stale()) {
          requestedRef.current.delete(key);
          return false;
        }
        const decoded = await predecode(img.dataUrl);
        if (stale()) {
          requestedRef.current.delete(key);
          return false;
        }
        if (!decoded) {
          requestedRef.current.delete(key);
          setFailed((prev) => (prev[key] ? prev : { ...prev, [key]: true }));
          return false;
        }
        // 等待期间可能已滚出保留窗口：丢弃结果，避免缓存无界增长。
        if (!requestedRef.current.has(key)) return false;
        const lay = layoutRef.current;
        const p = lay?.pages[i];
        if (p) {
          const top = tileTopAt(p, tile);
          const bottom = top + tileHeightAt(p, tile);
          if (bottom < keepRef.current.lo || top > keepRef.current.hi) {
            requestedRef.current.delete(key);
            return false;
          }
        }
        // 头部探测失败的在线页只有 (0,0) 占位：用这次真实解码的整页尺寸
        // 纠正一次布局，并按视口中心锚点还原滚动位置（见下方 reflow effect）。
        const current = dimsRef.current?.[i];
        if (
          current &&
          !correctedRef.current.has(i) &&
          shouldCorrectPageDims({
            origWidth: img.origWidth,
            origHeight: img.origHeight,
            tileWidth: img.width,
            tileHeight: img.height,
            currentWidth: current.width,
            currentHeight: current.height,
          })
        ) {
          correctedRef.current.add(i);
          const el = scrollerRef.current;
          reflowRef.current = {
            layout: layoutRef.current,
            top: el ? el.scrollTop : 0,
            vh: el ? el.clientHeight : 0,
          };
          setDims((prev) => {
            const target = prev?.[i];
            if (!prev || !target) return prev;
            if (
              target.width === img.origWidth &&
              target.height === img.origHeight
            ) {
              return prev;
            }
            const next = prev.slice();
            next[i] = { ...target, width: img.origWidth, height: img.origHeight };
            return next;
          });
        }
        setTiles((prev) =>
          prev[key] !== undefined ? prev : { ...prev, [key]: img.dataUrl },
        );
        return true;
      } catch {
        if (stale()) {
          requestedRef.current.delete(key);
          return false;
        }
        requestedRef.current.delete(key);
        setFailed((prev) => (prev[key] ? prev : { ...prev, [key]: true }));
        return false;
      }
    },
    [book.id, W],
  );

  tilesRef.current = tiles;
  failedRef.current = failed;

  const pumpQueue = useCallback(() => {
    // 真正的滚动空闲防抖：每次窗口替换都重排计时器。否则极速滚动期间
    // 第一个 120ms 计时器会在滚动中途给过期窗口发请求，占满后端串行
    // tile_lock，最终视口反而排在它们之后。
    if (pumpTimer.current) window.clearTimeout(pumpTimer.current);
    pumpTimer.current = window.setTimeout(() => {
      pumpTimer.current = 0;
      const run = () => {
        while (inflightRef.current < 4 && queueRef.current.length > 0) {
          const job = queueRef.current.shift();
          if (!job) break;
          if (job.epoch !== queueEpoch.current) continue;
          if (
            tilesRef.current[job.key] !== undefined ||
            failedRef.current[job.key]
          ) {
            continue;
          }
          inflightRef.current += 1;
          void loadTile(job.i, job.tile, job.epoch).finally(() => {
            inflightRef.current = Math.max(0, inflightRef.current - 1);
            run();
          });
        }
      };
      run();
    }, 120);
  }, [loadTile]);

  /* ---------- 窗口内请求 + 保留窗口外释放（只遍历窗口页） ---------- */
  const ensureTiles = useCallback(
    (top: number, vhNow: number) => {
      if (!layout || layout.pages.length === 0) return;
      const keepLo = top - vhNow * KEEP_SCREENS;
      const keepHi = top + vhNow * KEEP_SCREENS;
      const fetchLo = top - vhNow * MOUNT_BACK_SCREENS;
      const fetchHi = top + vhNow * MOUNT_AHEAD_SCREENS;
      keepRef.current = { lo: keepLo, hi: keepHi };
      const force = forceFetchRef.current;
      forceFetchRef.current = false;

      const inKeep = (key: string): boolean => {
        const [i, tile] = key.split(":").map(Number);
        const p = layout.pages[i];
        if (!p || !Number.isInteger(tile) || tile < 0 || tile >= p.tiles) {
          return false;
        }
        const tileTop = tileTopAt(p, tile);
        return (
          tileTop + tileHeightAt(p, tile) >= keepLo && tileTop <= keepHi
        );
      };

      setTiles((prev) => {
        let dropped = false;
        const next: Record<string, string> = {};
        for (const key of Object.keys(prev)) {
          if (inKeep(key)) {
            next[key] = prev[key];
          } else {
            dropped = true;
            requestedRef.current.delete(key);
          }
        }
        return dropped ? next : prev;
      });
      setFailed((prev) => {
        let dropped = false;
        const next: Record<string, true> = {};
        for (const key of Object.keys(prev)) {
          if (inKeep(key)) next[key] = true;
          else dropped = true;
        }
        return dropped ? next : prev;
      });

      const first = pageIndexAt(layout.pages, Math.max(0, fetchLo));
      const last = pageIndexAt(
        layout.pages,
        Math.min(layout.total - 0.001, Math.max(0, fetchHi)),
      );
      queueEpoch.current += 1;
      const epoch = queueEpoch.current;
      const nextQueue: Array<{
        i: number;
        tile: number;
        key: string;
        epoch: number;
      }> = [];
      for (let i = first; i <= last; i++) {
        const p = layout.pages[i];
        if (!p || p.dispH <= 0) continue;
        const tileH = p.dispH / p.tiles;
        const lo = Math.max(0, Math.floor((fetchLo - p.start) / tileH));
        const hi = Math.min(
          p.tiles - 1,
          Math.floor((fetchHi - p.start) / tileH),
        );
        for (let tile = lo; tile <= hi; tile++) {
          const key = `${i}:${tile}`;
          if (
            force ||
            (tiles[key] === undefined && failed[key] === undefined)
          ) {
            nextQueue.push({ i, tile, key, epoch });
          }
        }
      }
      // 最新视口整体替换旧队列：滚动过程中不堆积过期窗口。
      queueRef.current = nextQueue;
      if (nextQueue.length > 0) pumpQueue();
    },
    [layout, tiles, failed, pumpQueue],
  );

  /* ---------- 进度提交 ---------- */
  // 不变量（页/片解耦）：`lastProgress.page` 永远是**逻辑页 P**
  // （`layout.pages` 下标 = 后端 `get_webtoon_layout` 下标 = book.pageCount 内的页），
  // 不是 `get_webtoon_tile(P, tile)` 的 tile 号。Reader 拿它写 SQLite
  // `set_progress(page, scrollPct)` 并给 scrubber 显示 `page + 1 / pageCount`，
  // 因此无论一页被切成多少片，持久化进度都不会漂移。
  const commitProgress = useCallback(() => {
    const { pct: p, page } = lastProgress.current;
    onProgress(p, page);
  }, [onProgress]);

  /* ---------- 滚动：当前页 = 视口中心；触底吸附到最后一页 ---------- */
  const syncFromScroll = useCallback(
    (schedule = true) => {
      const el = scrollerRef.current;
      if (!el || !layout || layout.pages.length === 0) return;
      const top = el.scrollTop;
      const vhNow = el.clientHeight;
      // centerAnchor 返回逻辑页下标（页内比例与 tile 无关）。
      const anchor = centerAnchor(layout, top, vhNow);
      const rawMax = Math.max(0, layout.total - vhNow);
      // 触底判定用真实滚动几何（scrollTop + clientHeight >= scrollHeight - 2）。
      // 尾页常是版权页/窄条，视口中心线仍会停在倒数第二页；只看中心锚点
      // 会永远差一页，导致 current_page 到不了 page_count - 1。
      const atBottom = rawMax <= 0.5 || top + vhNow >= el.scrollHeight - 2;
      const page = atBottom ? layout.pages.length - 1 : anchor.page;
      lastProgress.current = {
        pct: atBottom ? 1 : clamp(top / Math.max(1, rawMax), 0, 1),
        page,
      };
      anchorRef.current = atBottom ? { page, frac: 1 } : anchor;
      edgeRef.current = {
        top: top <= 0.5,
        bottom: atBottom,
      };
      measuredRef.current = { layout, top, vh: vhNow };

      const lo = Math.max(
        0,
        Math.floor((top - vhNow * MOUNT_BACK_SCREENS) / 64) * 64,
      );
      const hi = Math.min(
        layout.total,
        Math.ceil((top + vhNow * MOUNT_AHEAD_SCREENS) / 64) * 64,
      );
      setWin((prev) => (prev.lo === lo && prev.hi === hi ? prev : { lo, hi }));

      ensureTiles(top, vhNow);
      if (atBottom && !bottomFlushed.current) {
        // 触底立即落库：400ms 防抖窗口内关窗/切页签会吞掉最后一次写入，
        // 留下「已读完却停在倒数第二页」的残留。
        bottomFlushed.current = true;
        window.clearTimeout(progressTimer.current);
        commitProgress();
      } else if (!atBottom) {
        bottomFlushed.current = false;
      }
      if (schedule && !atBottom) {
        window.clearTimeout(progressTimer.current);
        progressTimer.current = window.setTimeout(
          commitProgress,
          PROGRESS_COMMIT_MS,
        );
      }
    },
    [layout, ensureTiles, commitProgress],
  );
  const syncRef = useRef(syncFromScroll);
  syncRef.current = syncFromScroll;

  const onScroll = useCallback(() => {
    // 滚动开始 → 通知外层立即隐藏 HUD（150ms 节流，避免每帧回调）。
    if (onScrollStart) {
      const now = performance.now();
      if (now - scrollNotifyRef.current > 150) {
        scrollNotifyRef.current = now;
        onScrollStart();
      }
    }
    if (rafRef.current) return;
    rafRef.current = requestAnimationFrame(() => {
      rafRef.current = 0;
      const suppress = programmaticScroll.current;
      programmaticScroll.current = false;
      syncFromScroll(!suppress);
    });
  }, [onScrollStart, syncFromScroll]);

  /* ---------- 程序化滚动：记录标记，避免 scroll 事件重复提交 ---------- */
  const applyScrollTop = useCallback(
    (target: number) => {
      const el = scrollerRef.current;
      if (!el || !layout) return;
      const maxTop = Math.max(0, layout.total - el.clientHeight);
      const before = el.scrollTop;
      el.scrollTop = clamp(target, 0, maxTop);
      if (el.scrollTop !== before) programmaticScroll.current = true;
    },
    [layout],
  );

  /* ---------- 恢复位置：条漫记录优先，否则用进入时的页码 ---------- */
  useLayoutEffect(() => {
    if (!layout || restoreDone.current) return;
    const el = scrollerRef.current;
    if (!el || layout.pages.length === 0) return;
    const maxTop = Math.max(0, layout.total - el.clientHeight);
    let target = 0;
    if (restorePct >= 0) {
      target = restorePct * Math.max(1, layout.total - el.clientHeight);
    } else if (startPage > 0) {
      const p =
        layout.pages[Math.min(startPage, layout.pages.length - 1)];
      if (p) target = p.start;
    }
    const before = el.scrollTop;
    el.scrollTop = clamp(target, 0, maxTop);
    if (el.scrollTop !== before) programmaticScroll.current = true;
    restoreDone.current = true;
    layoutSigRef.current = { cw: layout.contentWidth, vh: el.clientHeight };
    // 首个窗口 + 进度（持久化由 Reader 决定，这里不落后端）。
    syncFromScroll(false);
    onProgress(lastProgress.current.pct, lastProgress.current.page, false);
  }, [layout, restorePct, startPage, syncFromScroll, onProgress]);

  /* ---------- 宽度/视口变化：保持视口中心页 + 页内比例 ---------- */
  useLayoutEffect(() => {
    if (!layout) return;
    const el = scrollerRef.current;
    if (!el) return;
    const sig = layoutSigRef.current;
    const cw = layout.contentWidth;
    const vhNow = el.clientHeight;
    if (!restoreDone.current) {
      sig.cw = cw;
      sig.vh = vhNow;
      return;
    }
    const widthChanged = sig.cw !== 0 && sig.cw !== cw;
    const heightChanged = sig.vh !== 0 && sig.vh !== vhNow;
    sig.cw = cw;
    sig.vh = vhNow;
    if (!widthChanged && !heightChanged) return;
    if (widthChanged) {
      // 用“旧布局 + 当前 scrollTop”重算中心锚点（用户可能刚滚过但尚未进 rAF），
      // 顶/底边缘直接贴边，避免宽度变化把贴边位置推离边缘。
      const prev = measuredRef.current;
      const currentTop = el.scrollTop;
      let atTop = edgeRef.current.top;
      let atBottom = edgeRef.current.bottom;
      if (prev.layout && prev.vh > 0) {
        const oldMax = Math.max(0, prev.layout.total - prev.vh);
        if (currentTop <= 0.5) atTop = true;
        if (currentTop >= oldMax - 0.5) atBottom = true;
      }
      if (atTop) {
        applyScrollTop(0);
      } else if (atBottom) {
        applyScrollTop(layout.total - vhNow);
      } else {
        // Use the last synced old position. `currentTop` may already have been
        // clamped by the browser because the new strip is shorter; deriving the
        // anchor from that clamped value would jump to a different page.
        const a = prev.layout
          ? centerAnchor(prev.layout, prev.top, prev.vh || vhNow)
          : anchorRef.current;
        const page = Math.max(
          0,
          Math.min(layout.pages.length - 1, a.page),
        );
        const p = layout.pages[page];
        if (p) {
          applyScrollTop(p.start + a.frac * p.dispH - vhNow * 0.5);
        }
      }
    }
    syncFromScroll(true);
  }, [
    layout,
    viewport.h,
    applyScrollTop,
    syncFromScroll,
  ]);

  /* ---------- 解码尺寸纠正后的滚动锚定（视觉中心不动，CLS = 0） ---------- */
  // 与新布局同一次 commit 执行：浏览器尚未绘制，因此不存在可见跳动。
  // 被纠正页在视口上方时等效 `scrollTop += deltaHeight`；在下方时锚点页
  // 的 start 不变，滚动位置保持。宽度锚定逻辑只看 contentWidth/viewport，
  // 两者的触发条件互不重叠，不会互相拉扯。
  useLayoutEffect(() => {
    const pending = reflowRef.current;
    if (!pending || !layout) return;
    if (!restoreDone.current) {
      reflowRef.current = null;
      return;
    }
    reflowRef.current = null;
    const el = scrollerRef.current;
    if (!el) return;
    const vhNow = pending.vh > 0 ? pending.vh : el.clientHeight;
    const target = reflowScrollTop(pending.layout, layout, pending.top, vhNow);
    const before = el.scrollTop;
    el.scrollTop = target;
    // 程序化滚动：不让 scroll 事件把它当成用户滚动重复提交进度。
    if (el.scrollTop !== before) programmaticScroll.current = true;
    // 只刷新布局快照/窗口/待提交进度，不额外调度一次落库。
    syncFromScroll(false);
  }, [layout, syncFromScroll]);

  /* ---------- 切片渲染宽变化：重新请求窗口（缩放窗口宽度时） ---------- */
  useEffect(() => {
    if (!restoreDone.current) return;
    syncRef.current(true);
  }, [W]);

  /* ---------- 后台预切：逐页物化后续页（事件驱动，不空转轮询） ---------- */
  // 逻辑页总数（= book.pageCount = 后端 layout.pages.length），预取游标 P 与
  // doneRef 都以逻辑页为单位；请求首片只是触发后端把该页整页切成片。
  //
  // 这里刻意**不做** `sleep(800); continue` 常驻轮询：前方窗口就绪即退出，
  // 由滚动（win.lo 变化）或恢复可见重新触发。最小化/隐藏时直接不启动，
  // 静默空闲态不产生任何定时器唤醒。
  const pageCount = layout?.pages.length ?? 0;
  useEffect(() => {
    if (pageCount === 0 || !appVisible) return;
    let alive = true;
    const gen = ++prefetchGen.current;
    // 在线源每页都要真实下载：预取窗口收紧到近前 1 页 / 向前 2 页；
    // 本地书保持 3/10。实际并发仍由后端 onlineConcurrency 信号量限制。
    const near = book.sourceType === "local" ? PREFETCH_NEAR : 1;
    const sweep = book.sourceType === "local" ? PREFETCH_SWEEP : 2;
    const run = async () => {
      // 滚动会反复重启本 effect：先等窗口稳定，避免每个中间窗口都预取一页。
      await sleep(PREFETCH_IDLE_MS);
      if (!alive || gen !== prefetchGen.current) return;
      while (alive && gen === prefetchGen.current) {
        const P = lastProgress.current.page;
        let target = -1;
        for (let c = P + 1; c <= P + near && c < pageCount; c++) {
          if (!doneRef.current.has(c)) {
            target = c;
            break;
          }
        }
        if (target < 0) {
          for (let c = P + near + 1; c < pageCount && c <= P + sweep; c++) {
            if (!doneRef.current.has(c)) {
              target = c;
              break;
            }
          }
        }
        // 有界预取：前方窗口已就绪就退出，等下一次滚动/可见性事件再踢。
        if (target < 0) return;
        // 请求首片 = 触发后端整页物化；顺带预解码存入可视缓存。
        await loadTile(target, 0);
        if (!alive || gen !== prefetchGen.current) return;
        doneRef.current.add(target);
        await sleep(30); // 连续预取之间的节流，不是轮询
      }
    };
    void run();
    return () => {
      alive = false;
    };
  }, [pageCount, book.id, book.sourceType, loadTile, appVisible, win.lo]);

  /* ---------- 卸载：立即提交进度并让在途请求失效 ---------- */
  useEffect(() => {
    return () => {
      requestGen.current += 1;
      prefetchGen.current += 1;
      queueEpoch.current += 1;
      queueRef.current = [];
      if (pumpTimer.current) {
        window.clearTimeout(pumpTimer.current);
        pumpTimer.current = 0;
      }
    };
  }, []);
  useEffect(
    () => () => {
      window.clearTimeout(progressTimer.current);
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
      commitProgress();
    },
    [commitProgress],
  );

  /* ---------- 键盘（捕获并拦截，防止 Reader 再翻页） ---------- */
  const onWebtoonKey = useCallback(
    (e: KeyboardEvent) => {
      const el = scrollerRef.current;
      if (!el) return;
      const target = e.target as HTMLElement | null;
      if (
        target?.closest(
          "[data-reader-hud], [role=dialog], [data-slot=slider], [data-tab-switcher]",
        )
      ) {
        return;
      }
      const step = el.clientHeight * 0.85;
      const sign = invertNav ? -1 : 1;
      const handled = (fn: () => void) => {
        e.preventDefault();
        e.stopPropagation();
        fn();
      };
      switch (e.key) {
        case "Home":
          handled(() => el.scrollTo({ top: 0 }));
          break;
        case "End":
          handled(() => el.scrollTo({ top: el.scrollHeight }));
          break;
        case " ":
        case "PageDown":
        case "ArrowDown":
        case "ArrowRight":
          handled(() => el.scrollBy({ top: step * sign, behavior: "auto" }));
          break;
        case "PageUp":
        case "ArrowUp":
        case "ArrowLeft":
          handled(() => el.scrollBy({ top: -step * sign, behavior: "auto" }));
          break;
      }
    },
    [invertNav],
  );

  const webtoonShortcuts = useMemo(() => {
    const map: Record<string, (event: KeyboardEvent) => void> = {};
    for (const key of [
      "Home",
      "End",
      " ",
      "PageDown",
      "PageUp",
      "ArrowDown",
      "ArrowUp",
      "ArrowRight",
      "ArrowLeft",
    ]) {
      map[key] = onWebtoonKey;
    }
    return map;
  }, [onWebtoonKey]);

  // 统一守卫：输入法组合中 / 输入框焦点放行；捕获阶段拦截，防止 Reader 再翻页。
  useGlobalShortcuts(webtoonShortcuts, { capture: true });

  /* ---------- Ctrl/Cmd+滚轮：宽度缩放（非 passive，普通滚轮照常滚动） ---------- */
  useEffect(() => {
    const el = scrollerRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey && !e.metaKey) {
        // 普通滚轮默认交给浏览器；开启反转时接管为反向滚动。
        if (!invertNav) return;
        e.preventDefault();
        e.stopPropagation();
        const delta = e.deltaMode === 1 ? e.deltaY * 16 : e.deltaY;
        el.scrollTop -= delta;
        return;
      }
      e.preventDefault();
      e.stopPropagation();
      const factor = Math.exp(-e.deltaY * 0.0025);
      const next = clamp(
        widthRef.current * factor,
        MIN_WIDTH_PCT,
        MAX_WIDTH_PCT,
      );
      if (Math.abs(next - widthRef.current) >= 0.1) onWidthChange(next);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, [invertNav, onWidthChange]);

  /* ---------- 跳转句柄（进度条点击 / 目录跳页 / 前后翻动） ---------- */
  useImperativeHandle(
    ref,
    () => ({
      scrollToPct: (target: number) => {
        if (!layout) return;
        const el = scrollerRef.current;
        if (!el) return;
        applyScrollTop(
          clamp(target, 0, 1) * Math.max(1, layout.total - el.clientHeight),
        );
        syncFromScroll(true);
      },
      scrollToPage: (page: number) => {
        if (!layout || layout.pages.length === 0) return;
        const el = scrollerRef.current;
        if (!el) return;
        const p =
          layout.pages[
            clamp(Math.round(page), 0, layout.pages.length - 1)
          ];
        if (!p) return;
        // 让目标页中心对准视口中心：跳页后页码标签立即落在该页。
        applyScrollTop(p.start + p.dispH * 0.5 - el.clientHeight * 0.5);
        syncFromScroll(true);
      },
      scrollByViewport: (screens: number) => {
        const el = scrollerRef.current;
        if (!el) return;
        el.scrollBy({ top: el.clientHeight * screens, behavior: "auto" });
      },
      getProgress: () => {
        const el = scrollerRef.current;
        if (el && layout && layout.pages.length > 0) {
          const top = el.scrollTop;
          const vhNow = el.clientHeight;
          const rawMax = Math.max(0, layout.total - vhNow);
          // 与 syncFromScroll 同源：触底吸附到最后一页，卸载快照不会回退。
          const atBottom = rawMax <= 0.5 || top + vhNow >= el.scrollHeight - 2;
          const page = atBottom
            ? layout.pages.length - 1
            : pageIndexAt(layout.pages, top + vhNow * 0.5);
          lastProgress.current = {
            pct: atBottom ? 1 : clamp(top / Math.max(1, rawMax), 0, 1),
            page,
          };
        }
        return { ...lastProgress.current };
      },
    }),
    [layout, applyScrollTop, syncFromScroll],
  );

  /* ---------- 指针：单击切 HUD；双指捏合调宽度 ---------- */
  const onPointerDown = (e: React.PointerEvent) => {
    // 捕获指针：在 HUD/窗口外释放也会收到 up/cancel，避免残留指针
    // 把下一次单指操作误判成双指捏合。
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      /* 某些合成事件不支持捕获；up/cancel 仍会清理 */
    }
    pointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (pointersRef.current.size === 2) {
      const [a, b] = [...pointersRef.current.values()];
      pinchRef.current = {
        dist: Math.hypot(a.x - b.x, a.y - b.y),
        width: widthRef.current,
      };
      tapRef.current.id = -1;
    } else if (pointersRef.current.size === 1) {
      tapRef.current = {
        x: e.clientX,
        y: e.clientY,
        t: Date.now(),
        id: e.pointerId,
      };
    }
  };
  const onPointerMove = (e: React.PointerEvent) => {
    if (!pointersRef.current.has(e.pointerId)) return;
    if (e.buttons === 0) {
      // 丢失 up（例如系统对话框/窗口失焦）时，move 的 buttons 归零即视为
      // 已释放；先清理该指针，避免状态泄漏。
      pointersRef.current.delete(e.pointerId);
      if (pointersRef.current.size < 2) pinchRef.current.dist = 0;
      tapRef.current.id = -1;
      return;
    }
    pointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (pointersRef.current.size < 2) return;
    const [a, b] = [...pointersRef.current.values()];
    const dist = Math.hypot(a.x - b.x, a.y - b.y);
    const pinch = pinchRef.current;
    if (pinch.dist <= 0 || dist <= 0) return;
    const next = clamp(
      pinch.width * (dist / pinch.dist),
      MIN_WIDTH_PCT,
      MAX_WIDTH_PCT,
    );
    if (Math.abs(next - widthRef.current) >= 0.5) onWidthChange(next);
  };
  const endPointer = (e: React.PointerEvent) => {
    pointersRef.current.delete(e.pointerId);
    if (pointersRef.current.size < 2) pinchRef.current.dist = 0;
    const tap = tapRef.current;
    if (
      e.pointerId === tap.id &&
      Math.hypot(e.clientX - tap.x, e.clientY - tap.y) < 6 &&
      Date.now() - tap.t < 400 &&
      !(e.target as HTMLElement).closest("button")
    ) {
      onTap();
    }
    tapRef.current.id = -1;
  };
  const cancelPointer = (e: React.PointerEvent) => {
    pointersRef.current.delete(e.pointerId);
    if (pointersRef.current.size < 2) pinchRef.current.dist = 0;
    tapRef.current.id = -1;
  };

  useEffect(() => {
    const clear = () => {
      pointersRef.current.clear();
      pinchRef.current.dist = 0;
      tapRef.current.id = -1;
    };
    window.addEventListener("blur", clear);
    return () => window.removeEventListener("blur", clear);
  }, []);

  const retryTile = (key: string) => {
    const [i, tile] = key.split(":").map(Number);
    if (!Number.isInteger(i) || !Number.isInteger(tile)) return;
    requestedRef.current.delete(key);
    setFailed((prev) => {
      if (!prev[key]) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
    void loadTile(i, tile);
  };
  // 唤醒自愈 effect 是一次性挂载，经 ref 取最新闭包，避免调用过期的 loadTile。
  const retryTileRef = useRef(retryTile);
  retryTileRef.current = retryTile;

  /* ---------- 休眠唤醒自愈：恢复可见时校验视口内切片 ----------
     GPU 纹理重置会让已解码切片变空白；对 complete 且 naturalWidth=0 或
     decode() 拒绝的切片丢缓存静默重取，单次唤醒最多修复 3 片。 */
  useEffect(() => {
    let timer = 0;
    const heal = () => {
      if (document.hidden) return;
      const root = scrollerRef.current;
      if (!root || !root.isConnected) return;
      const imgs = Array.from(
        root.querySelectorAll<HTMLImageElement>(".webtoon-tile img"),
      ).slice(0, 8);
      void Promise.allSettled(
        imgs.map(async (img) => {
          if (img.complete && img.naturalWidth === 0) return img;
          try {
            await img.decode();
            return null;
          } catch {
            return img;
          }
        }),
      ).then((results) => {
        if (!root.isConnected) return;
        const keys = results
          .map((r) => {
            if (r.status !== "fulfilled" || !r.value) return null;
            const tile = (r.value as HTMLImageElement).closest(".webtoon-tile");
            const key = tile?.getAttribute("data-key") ?? "";
            return key || null;
          })
          .filter((key): key is string => Boolean(key));
        for (const key of keys.slice(0, 3)) {
          if (tilesRef.current[key]) retryTileRef.current(key);
        }
      });
    };
    const schedule = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(heal, 400);
    };
    document.addEventListener("visibilitychange", schedule);
    window.addEventListener("focus", schedule);
    return () => {
      document.removeEventListener("visibilitychange", schedule);
      window.removeEventListener("focus", schedule);
      window.clearTimeout(timer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /* ---------- 只渲染窗口内切片（DOM 数量有界） ---------- */
  const tileNodes = useMemo<ReactNode>(() => {
    if (!layout || layout.pages.length === 0 || win.hi <= win.lo) return null;
    const out: ReactNode[] = [];
    const first = pageIndexAt(layout.pages, win.lo);
    const last = pageIndexAt(
      layout.pages,
      Math.min(layout.total - 0.001, win.hi),
    );
    for (let i = first; i <= last; i++) {
      const p = layout.pages[i];
      if (!p || p.dispH <= 0) continue;
      const visLo = Math.max(win.lo, p.start);
      const visHi = Math.min(win.hi, p.start + p.dispH);
      if (visHi <= visLo) continue;
      const tileH = p.dispH / p.tiles;
      const tLo = Math.max(0, Math.floor((visLo - p.start) / tileH));
      const tHi = Math.min(
        p.tiles - 1,
        Math.floor((visHi - p.start - 0.001) / tileH),
      );
      for (let tile = tLo; tile <= tHi; tile++) {
        const key = `${i}:${tile}`;
        const top = tileTopAt(p, tile);
        const height = tileHeightAt(p, tile);
        const src = tiles[key];
        const isFailed = failed[key] === true;
        out.push(
          <div
            key={key}
            data-key={key}
            className="webtoon-tile"
            style={{ top, height }}
          >
            {src ? (
              <img
                src={src}
                alt={t("reader.page.alt", { page: i + 1 })}
                draggable={false}
                onError={() =>
                  setFailed((prev) =>
                    prev[key] ? prev : { ...prev, [key]: true },
                  )
                }
              />
            ) : isFailed ? (
              <button
                type="button"
                className="webtoon-tile-fail"
                onClick={() => retryTile(key)}
              >
                {t("reader.webtoon.tileFailed")}
              </button>
            ) : null}
          </div>,
        );
      }
    }
    return out;
  }, [layout, win, tiles, failed, t]);

  // 容器必须始终挂载：首次布局前 scrollerRef 为空，否则尺寸观察永远拿不到宽度。
  return (
    <div
      ref={scrollerRef}
      className="webtoon-scroll"
      onScroll={onScroll}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={endPointer}
      onPointerCancel={cancelPointer}
      onLostPointerCapture={cancelPointer}
    >
      {err ? (
        <div className="reader-center">
          <ErrorState
            message={t("reader.error.detail", {
              prefix: t("reader.webtoon.layoutFailed"),
              detail: err,
            })}
          />
        </div>
      ) : !dims || !layout || vw <= 0 ? (
        <div className="reader-center">
          <PixelPet mode="loading" message={t("reader.webtoon.loading")} />
        </div>
      ) : (
        <div className="webtoon-stage" style={{ height: layout.total }}>
          <div
            className="webtoon-strip"
            style={{ width: layout.contentWidth, height: layout.total }}
          >
            {tileNodes}
          </div>
        </div>
      )}
    </div>
  );
});

export default WebtoonView;
