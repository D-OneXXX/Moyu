import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import {
  BookMarked,
  BookOpen,
  BookX,
  Check,
  Cloud,
  FolderPlus,
  ListChecks,
  Loader2,
  Plus,
  ShieldCheck,
  Trash2,
} from "lucide-react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { useI18n, translate } from "@/i18n";
import { useDropImport } from "@/features/import/DropImportProvider";
import { useSafeMode } from "@/features/safeMode/SafeModeContext";
import { useWorkspace } from "@/features/workspace/WorkspaceContext";
import { recordBreadcrumb } from "@/features/resilience";
import { useAppVisible, isAppVisible } from "@/features/performance/visibility";
import {
  api,
  isOnlineEnabled,
  type BookInfo,
  type Dashboard,
  type LibraryStats,
  type TagInfo,
} from "@/lib/tauri";
import { sourceDisplay } from "@/lib/sourceDisplay";
import { LIBRARY_REFRESH_EVENT } from "@/lib/events";
import { libraryWindow } from "@/lib/libraryWindow";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import BookCard from "@/components/BookCard";
import BookDetailSheet from "@/components/BookDetailSheet";
import ContextMenu from "@/components/ContextMenu";
import ConfirmDialog from "@/components/ConfirmDialog";
import ErrorState from "@/components/ErrorState";
import PixelPet from "@/components/PixelPet";
import { toast, toastErr } from "@/components/Toast";
import { localizeBackendError } from "@/features/errors/localize";
import {
  enableOnlineDirect,
  isFeatureDisabledError,
} from "@/features/online/direct";
import {
  isFeatureEnabled,
  useFeatureEnabled,
} from "@/features/features";
import LibraryFilters, {
  type ReadingFilter,
  type SortMode,
  type SourceFilter,
} from "@/components/library/LibraryFilters";
import LibrarySearch from "@/components/library/LibrarySearch";
import LibrarySelectionBar from "@/components/library/LibrarySelectionBar";
import LibrarySkeleton from "@/components/library/LibrarySkeleton";
import RelocateDialog from "@/components/library/RelocateDialog";
import OpdsBrowserDialog from "@/components/library/OpdsBrowserDialog";
import TagManagerDialog from "@/components/library/TagManagerDialog";
import BatchTagDialog from "@/components/library/BatchTagDialog";

const GROUP_KEY = "mr-library-group-series";
const FILTER_KEY = "mr-library-source-filter";
/** ADR-018：书库分页每页 60 本；DOM 只渲染视口附近的行。 */
const PAGE_SIZE = 60;
/** 网格列间距（与 grid gap-4 一致）与卡片非封面部分的估算高度。 */
const GRID_GAP = 16;
const CARD_CHROME = 112;
const FALLBACK_ROW_HEIGHT = 320;
/** 视口上下各多渲染的行数，吸收行高估算误差与快速滚动。 */
const OVERSCAN_ROWS = 3;

interface CtxMenuState {
  x: number;
  y: number;
  bookId: string;
}

function readGrouping(): boolean {
  try {
    const raw = localStorage.getItem(GROUP_KEY);
    if (raw === "0") return false;
    if (raw === "1") return true;
  } catch {
    /* 忽略隐私模式下的存储异常 */
  }
  return true;
}

function readSourceFilter(): SourceFilter {
  try {
    const raw = localStorage.getItem(FILTER_KEY);
    if (raw === "all" || raw === "local" || raw === "online") return raw;
  } catch {
    /* 忽略 */
  }
  return "all";
}

/** 后端中文详情只在中文界面直出；其余语言走稳定码/泛化本地化。 */
function notifyError(cmd: string, error: unknown): void {
  toastErr(cmd, error);
}

/** 阅读状态筛选：未读只看从未推进过的书；在读/已读完按末页判定。 */
function matchesReadingFilter(book: BookInfo, filter: ReadingFilter): boolean {
  if (filter === "all") return true;
  const finished =
    book.pageCount > 0 && book.currentPage + 1 >= book.pageCount;
  if (filter === "finished") return finished;
  if (filter === "unread") return book.currentPage === 0 && !book.updatedAt;
  return book.currentPage > 0 && book.currentPage + 1 < book.pageCount;
}

/** 书库粘贴直达只接受单个 http(s) 或 tg:// 链接。 */
function pastedLink(raw: string): string | null {
  const value = raw.trim();
  if (!value || /\s/.test(value)) return null;
  if (/^tg:\/\//i.test(value)) return value;
  try {
    const url = new URL(value);
    if (url.protocol !== "http:" && url.protocol !== "https:") return null;
    if (!url.hostname) return null;
    return url.href;
  } catch {
    return null;
  }
}

/** Telegram 频道根链接需要交给 /browser 展开章节，而不是直接解析成书。 */
function isTelegramChannelRoot(raw: string): boolean {
  const value = raw.trim().toLowerCase();
  if (value.startsWith("tg://")) return true;
  try {
    const url = new URL(raw);
    if (!["t.me", "telegram.me"].includes(url.hostname.toLowerCase())) {
      return false;
    }
    const segments = url.pathname.split("/").filter(Boolean);
    return (
      segments.length === 1 ||
      (segments[0] === "s" && segments.length === 2)
    );
  } catch {
    return false;
  }
}

function isEditableElement(node: EventTarget | null): boolean {
  if (!(node instanceof HTMLElement)) return false;
  const tag = node.tagName.toLowerCase();
  return (
    tag === "input" ||
    tag === "textarea" ||
    tag === "select" ||
    node.isContentEditable
  );
}

/**
 * 书库主页（`/`）— 冰蓝胶囊浅色画布：
 * 大标题 + 胶囊搜索 + 分段筛选 + 书卡网格 + 详情 Sheet。
 * 导入、拖放、多选、右键菜单与在线直读门控保持既有行为。
 */
export default function LibraryPage() {
  const nav = useNavigate();
  const ws = useWorkspace();
  const { t, locale, formatNumber } = useI18n();
  const { active: safeMode } = useSafeMode();
  const opdsEnabled = useFeatureEnabled("opds");
  // 最小化/隐藏时跳过网格度量重算，恢复可见后重算一次。
  const appVisible = useAppVisible();
  const [groupSeries, setGroupSeries] = useState(readGrouping);
  // 方案 C：默认「最近打开」（后端按 last_opened_at 排序）；可切「最近阅读」。
  const [sortMode, setSortMode] = useState<SortMode>("recentOpened");
  const [sourceFilter, setSourceFilter] = useState(readSourceFilter);
  const [readingFilter, setReadingFilter] = useState<ReadingFilter>("all");
  // 21-1：收藏/标签筛选由后端执行（跨分页完整），标签定义全局共享。
  const [favoriteOnly, setFavoriteOnly] = useState(false);
  const [tagFilter, setTagFilter] = useState<number | null>(null);
  const [tags, setTags] = useState<TagInfo[]>([]);
  const [tagManagerOpen, setTagManagerOpen] = useState(false);
  const [batchTagOpen, setBatchTagOpen] = useState(false);
  const [favoriteBusy, setFavoriteBusy] = useState(false);
  const [dash, setDash] = useState<Dashboard | null>(null);
  // ADR-032：后端聚合的合集计数；命令失败时为 null，回落本地已加载页计数。
  const [stats, setStats] = useState<LibraryStats | null>(null);
  const [books, setBooks] = useState<BookInfo[]>([]);
  const [allBooks, setAllBooks] = useState<BookInfo[]>([]);
  const [query, setQuery] = useState("");
  const [debounced, setDebounced] = useState("");
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  // ADR-018 分页游标：null 表示已到末页；search 变化时 reload 覆盖为首页游标。
  const [cursor, setCursor] = useState<string | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);
  const loadingMoreRef = useRef(false);
  /** 查询代际：搜索/刷新期间到达的过期分页响应一律丢弃。 */
  const loadSeqRef = useRef(0);
  const loadMoreRef = useRef<HTMLDivElement>(null);
  // 窗口化：滚动位置 + 网格列数/单行高度（ResizeObserver 实测宽度估算）。
  const gridRef = useRef<HTMLDivElement>(null);
  const [scroll, setScroll] = useState({ top: 0, viewport: 600 });
  const [metrics, setMetrics] = useState({
    columns: 2,
    rowHeight: FALLBACK_ROW_HEIGHT,
  });

  // 详情 Sheet：保留书籍快照，列表刷新时用最新数据覆盖展示。
  const [selectedBook, setSelectedBook] = useState<BookInfo | null>(null);
  const [sheetOpen, setSheetOpen] = useState(false);
  // 远程书库（OPDS）：只读目录，下载后进入现有阅读管线。
  const [opdsOpen, setOpdsOpen] = useState(false);
  // 失效路径重定位引导（不进入 Reader，先让用户重新指定位置）。
  const [relocatingBook, setRelocatingBook] = useState<BookInfo | null>(null);

  // 多选 + 右键菜单 + 删除确认
  const [selectMode, setSelectMode] = useState(false);
  const [demoLoading, setDemoLoading] = useState(false);
  const [checkedIds, setCheckedIds] = useState<Set<string>>(() => new Set());
  const [ctxMenu, setCtxMenu] = useState<CtxMenuState | null>(null);
  const [confirmDelete, setConfirmDelete] = useState<BookInfo[] | null>(null);

  // 导入由应用级 Provider 统一管理：任意页面拖放都可用，单飞锁跨路由生效。
  const { importPaths, importing } = useDropImport();

  useEffect(() => {
    try {
      localStorage.setItem(GROUP_KEY, groupSeries ? "1" : "0");
    } catch {
      /* 忽略 */
    }
  }, [groupSeries]);

  useEffect(() => {
    try {
      localStorage.setItem(FILTER_KEY, sourceFilter);
    } catch {
      /* 忽略 */
    }
  }, [sourceFilter]);

  useEffect(() => {
    const timer = window.setTimeout(() => setDebounced(query.trim()), 250);
    return () => window.clearTimeout(timer);
  }, [query]);

  const reload = useCallback(async (q: string) => {
    const seq = ++loadSeqRef.current;
    setLoading(true);
    setLoadError(null);
    setLoadingMore(false);
    loadingMoreRef.current = false;
    try {
      const [d, page, libraryStats] = await Promise.all([
        api.getDashboard(),
        api.listBooksPage({
          query: q.length > 0 ? q : null,
          limit: PAGE_SIZE,
          favoriteOnly,
          tagId: tagFilter,
          sortBy: sortMode,
        }),
        // ADR-032：合集计数走一次分组聚合，搜索态不再取全库列表。
        api.libraryStats().catch(() => null),
      ]);
      // 慢请求晚到：直接丢弃，绝不覆盖更新的搜索结果。
      if (seq !== loadSeqRef.current) return;
      setDash(d);
      setBooks(page.items);
      setCursor(page.nextCursor);
      setStats(libraryStats);
      setAllBooks(page.items);
    } catch (e) {
      if (seq !== loadSeqRef.current) return;
      setLoadError(localizeBackendError(e));
      notifyError("list_books_page", e);
      setCursor(null);
    } finally {
      if (seq === loadSeqRef.current) setLoading(false);
    }
  }, [favoriteOnly, sortMode, tagFilter]);

  useEffect(() => {
    void reload(debounced);
  }, [debounced, reload]);

  // 21-1：标签定义全局共享（筛选下拉、详情面板与批量对话框）。
  const refreshTags = useCallback(async () => {
    try {
      setTags(await api.listTags());
    } catch {
      /* 非致命：保留上一次已知标签，书库仍可正常阅读。 */
    }
  }, []);

  useEffect(() => {
    void refreshTags();
  }, [refreshTags]);

  // 选中的标签被删除后立刻回落「全部标签」，避免空白筛选。
  useEffect(() => {
    if (tagFilter !== null && !tags.some((tag) => tag.id === tagFilter)) {
      setTagFilter(null);
    }
  }, [tags, tagFilter]);

  // 卸载即作废在途请求，避免组件销毁后仍写入状态。
  useEffect(() => () => {
    loadSeqRef.current += 1;
  }, []);

  // 协同配对回传导入完成 / 其他页面触发刷新。
  useEffect(() => {
    const refresh = () => void reload(debounced);
    window.addEventListener(LIBRARY_REFRESH_EVENT, refresh);
    return () => window.removeEventListener(LIBRARY_REFRESH_EVENT, refresh);
  }, [debounced, reload]);

  const visibleBooks = useMemo(() => {
    const localOnly = safeMode
      ? books.filter((book) => book.sourceType === "local")
      : books;
    const filtered =
      sourceFilter === "all"
        ? localOnly
        : localOnly.filter(
            (book) =>
              (book.sourceType === "local") === (sourceFilter === "local"),
          );
    // 方案 C + 21-1：排序（最近打开 / 最近阅读 / 收藏置顶）全部由后端
    // 游标排序完成，前端只做来源与阅读状态的本地叠加筛选。
    return readingFilter === "all"
      ? filtered
      : filtered.filter((book) => matchesReadingFilter(book, readingFilter));
  }, [books, readingFilter, sourceFilter, safeMode]);

  const accessibleAllBooks = useMemo(
    () =>
      safeMode
        ? allBooks.filter((book) => book.sourceType === "local")
        : allBooks,
    [allBooks, safeMode],
  );

  // ADR-032：合集计数优先用后端聚合映射（全局口径，搜索/筛选不改变总话数）；
  // `safeMode` 取全局本地口径 `localSeriesCounts`。命令不可用时回落到
  // 已加载页的本地计数，保证旧后端/离线仍能显示。
  const seriesCounts = useMemo(() => {
    const counts = new Map<string, number>();
    const remote = stats
      ? safeMode
        ? stats.localSeriesCounts
        : stats.seriesCounts
      : null;
    if (remote) {
      // 后端已把 series_id trim 并丢弃空白键，这里直接按映射取值。
      for (const [sid, count] of Object.entries(remote)) counts.set(sid, count);
      return counts;
    }
    for (const book of accessibleAllBooks) {
      const sid = book.seriesId?.trim();
      if (sid) counts.set(sid, (counts.get(sid) ?? 0) + 1);
    }
    return counts;
  }, [stats, safeMode, accessibleAllBooks]);

  const displayBooks = useMemo(() => {
    if (!groupSeries) {
      return visibleBooks.map((book) => {
        const sid = book.seriesId?.trim();
        return { book, seriesCount: sid ? seriesCounts.get(sid) ?? 1 : 1 };
      });
    }

    // 方案 C：代表卡取「当前排序键最大」的那本——最近打开模式看
    // lastOpenedAt，最近阅读模式看 updatedAt。
    const rank = (b: BookInfo) => {
      const base =
        sortMode === "recentRead" ? b.updatedAt : b.lastOpenedAt || b.updatedAt;
      return sortMode === "favoritesFirst"
        ? `${b.isFavorite ? "1" : "0"}:${base}`
        : base;
    };
    const groups = new Map<string, { book: BookInfo; filteredCount: number }>();
    for (const book of visibleBooks) {
      const sid = book.seriesId?.trim();
      const key = sid ? `series:${sid}` : `book:${book.id}`;
      const existing = groups.get(key);
      if (!existing) {
        groups.set(key, { book, filteredCount: 1 });
      } else {
        existing.filteredCount += 1;
        if (rank(book) > rank(existing.book)) existing.book = book;
      }
    }
    return [...groups.entries()].map(([key, group]) => {
      const sid = key.startsWith("series:") ? key.slice("series:".length) : "";
      return {
        book: group.book,
        seriesCount: sid ? seriesCounts.get(sid) ?? group.filteredCount : 1,
      };
    });
  }, [visibleBooks, groupSeries, sortMode, seriesCounts]);

  // 追加下一页：游标驱动，search 重置由 reload 完成；loadingMoreRef 防止
  // 哨兵在单页在途期间重复触发。
  const loadNextPage = useCallback(async () => {
    if (cursor === null || loadingMoreRef.current) return;
    const seq = loadSeqRef.current;
    loadingMoreRef.current = true;
    setLoadingMore(true);
    try {
      const page = await api.listBooksPage({
        query: debounced.length > 0 ? debounced : null,
        cursor,
        limit: PAGE_SIZE,
        favoriteOnly,
        tagId: tagFilter,
        sortBy: sortMode,
      });
      // 期间发生过搜索/刷新：这一页属于旧查询，追加会污染新列表。
      if (seq !== loadSeqRef.current) return;
      setBooks((prev) => [...prev, ...page.items]);
      // ADR-032：`allBooks` 统一为「已加载页」累积（搜索态也只累积搜索页）。
      setAllBooks((prev) => [...prev, ...page.items]);
      setCursor(page.nextCursor);
    } catch (e) {
      if (seq === loadSeqRef.current) notifyError("list_books_page", e);
    } finally {
      loadingMoreRef.current = false;
      setLoadingMore(false);
    }
  }, [cursor, debounced, favoriteOnly, sortMode, tagFilter]);

  // 网格列数与单行高度：ResizeObserver 读实际宽度，按 3:4 封面估算行高；
  // overscan 吸收估算误差，避免硬编码响应式断点。
  useEffect(() => {
    const grid = gridRef.current;
    if (!grid || typeof ResizeObserver === "undefined") return;
    const measure = () => {
      // 主窗最小化/隐藏时不读 computedStyle、不重算行高（静默态零布局抖动）。
      if (!isAppVisible()) return;
      const cols = Math.max(
        1,
        getComputedStyle(grid)
          .gridTemplateColumns.split(" ")
          .filter(Boolean).length,
      );
      const cardW = (grid.clientWidth - (cols - 1) * GRID_GAP) / cols;
      const rowH = cardW * (4 / 3) + CARD_CHROME + GRID_GAP;
      setMetrics({
        columns: cols,
        rowHeight: rowH > 0 ? rowH : FALLBACK_ROW_HEIGHT,
      });
    };
    const observer = new ResizeObserver(measure);
    observer.observe(grid);
    measure();
    return () => observer.disconnect();
  }, [displayBooks.length, loading, loadError, appVisible]);

  // 滚动位置：AppShell 的 <main> 是真实滚动容器，向上查找最近的
  // overflow-y 容器；rAF 节流，避免每个 scroll 事件都同步 setState。
  useEffect(() => {
    const grid = gridRef.current;
    if (!grid) return;
    let scroller: HTMLElement | null = grid.parentElement;
    while (scroller) {
      const oy = getComputedStyle(scroller).overflowY;
      if (oy === "auto" || oy === "scroll") break;
      scroller = scroller.parentElement;
    }
    const scrollTarget: EventTarget = scroller ?? window;
    let frame = 0;
    const update = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        const gridTop = grid.getBoundingClientRect().top;
        if (scroller) {
          const rect = scroller.getBoundingClientRect();
          setScroll({
            top: Math.max(0, rect.top - gridTop),
            viewport: scroller.clientHeight,
          });
        } else {
          setScroll({
            top: Math.max(0, -gridTop),
            viewport: window.innerHeight,
          });
        }
      });
    };
    scrollTarget.addEventListener("scroll", update, { passive: true });
    window.addEventListener("resize", update);
    update();
    return () => {
      cancelAnimationFrame(frame);
      scrollTarget.removeEventListener("scroll", update);
      window.removeEventListener("resize", update);
    };
  }, [displayBooks.length, loading, loadError]);

  const rowCount = Math.ceil(displayBooks.length / metrics.columns);
  const { start, end } = libraryWindow(
    scroll.top,
    scroll.viewport,
    metrics.rowHeight,
    OVERSCAN_ROWS,
    rowCount,
  );
  const itemStart = start * metrics.columns;
  const itemEnd = Math.min(displayBooks.length, end * metrics.columns);
  const windowedBooks = useMemo(
    () => displayBooks.slice(itemStart, itemEnd),
    [displayBooks, itemStart, itemEnd],
  );

  const hasMore = cursor !== null;

  // 底部哨兵接近视口时自动追加下一页；按钮仍保留为键盘/读屏的显式入口。
  useEffect(() => {
    if (!hasMore || loading) return;
    const node = loadMoreRef.current;
    if (!node || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          void loadNextPage();
        }
      },
      { rootMargin: "600px 0px" },
    );
    observer.observe(node);
    return () => observer.disconnect();
  }, [hasMore, loading, loadNextPage]);

  const checkedBooks = useMemo(
    () => visibleBooks.filter((book) => checkedIds.has(book.id)),
    [visibleBooks, checkedIds],
  );
  const checkedHasLocal = checkedBooks.some((book) => book.sourceType === "local");
  const checkedHasOnline = checkedBooks.some((book) => book.sourceType !== "local");
  const batchDeleteLabel =
    checkedHasLocal && checkedHasOnline
      ? t("library.deleteMixed")
      : checkedHasOnline
        ? t("library.deleteOnline")
        : t("library.deleteLocal");

  // 搜索/来源筛选变化后，已勾选但不再可见的书不应继续留在批量集合里。
  useEffect(() => {
    setCheckedIds((prev) => {
      if (prev.size === 0) return prev;
      const next = new Set(
        [...prev].filter((id) =>
          visibleBooks.some((book) => book.id === id),
        ),
      );
      return next.size === prev.size ? prev : next;
    });
  }, [visibleBooks]);

  // 选中的书从刷新结果里消失（被删除/查询变化）时关闭详情 Sheet。
  useEffect(() => {
    if (!selectedBook || loading) return;
    if (!visibleBooks.some((book) => book.id === selectedBook.id)) {
      setSheetOpen(false);
      setSelectedBook(null);
    }
  }, [visibleBooks, selectedBook, loading]);

  const sheetBook = useMemo(() => {
    if (!selectedBook) return null;
    return (
      books.find((book) => book.id === selectedBook.id) ??
      allBooks.find((book) => book.id === selectedBook.id) ??
      selectedBook
    );
  }, [books, allBooks, selectedBook]);

  const detailSeriesBooks = useMemo(() => {
    const sid = selectedBook?.seriesId?.trim();
    if (!sid) return undefined;
    const list = accessibleAllBooks.filter((book) => book.seriesId?.trim() === sid);
    if (list.length === 0) return undefined;
    return [...list].sort((a, b) => {
      const ai = a.chapterIndex ?? Number.MAX_SAFE_INTEGER;
      const bi = b.chapterIndex ?? Number.MAX_SAFE_INTEGER;
      if (ai !== bi) return ai - bi;
      return (
        a.title.localeCompare(b.title, locale, {
          numeric: true,
          sensitivity: "base",
        }) || a.updatedAt.localeCompare(b.updatedAt)
      );
    });
  }, [accessibleAllBooks, selectedBook, locale]);

  const commitSearch = useCallback(() => {
    setDebounced(query.trim());
  }, [query]);

  const openDetail = useCallback((book: BookInfo) => {
    setSelectedBook(book);
    setSheetOpen(true);
  }, []);

  const findBook = useCallback(
    (bookId: string) =>
      books.find((item) => item.id === bookId) ??
      allBooks.find((item) => item.id === bookId) ??
      null,
    [books, allBooks],
  );

  /** 21-1：同步更新所有书籍快照（分页列表、合集代表与详情面板）。 */
  const patchBook = useCallback(
    (bookId: string, updater: (book: BookInfo) => BookInfo) => {
      setBooks((prev) =>
        prev.map((item) => (item.id === bookId ? updater(item) : item)),
      );
      setAllBooks((prev) =>
        prev.map((item) => (item.id === bookId ? updater(item) : item)),
      );
      setSelectedBook((prev) =>
        prev && prev.id === bookId ? updater(prev) : prev,
      );
    },
    [],
  );

  // 收藏星标：点击即乐观更新，失败回滚并提示。
  const toggleFavorite = useCallback(
    async (bookId: string, favorite: boolean) => {
      const previous = findBook(bookId)?.isFavorite ?? false;
      patchBook(bookId, (book) => ({ ...book, isFavorite: favorite }));
      try {
        await api.setBookFavorite(bookId, favorite);
      } catch (e) {
        patchBook(bookId, (book) => ({ ...book, isFavorite: previous }));
        notifyError("set_book_favorite", e);
      }
    },
    [findBook, patchBook],
  );

  // 详情面板：勾选/取消标签，即时自动保存。
  const setBookTagsFor = useCallback(
    async (bookId: string, tagIds: number[]) => {
      const byId = new Map(tags.map((tag) => [tag.id, tag]));
      patchBook(bookId, (book) => ({
        ...book,
        tags: tagIds
          .map((id) => byId.get(id))
          .filter((tag): tag is TagInfo => tag !== undefined),
      }));
      try {
        await api.setBookTags(bookId, tagIds);
        void refreshTags();
      } catch (e) {
        notifyError("set_book_tags", e);
        try {
          const fresh = await api.getBook(bookId);
          patchBook(bookId, () => fresh);
        } catch {
          /* 回读失败时保留乐观值，下次刷新会纠正。 */
        }
      }
    },
    [tags, patchBook, refreshTags],
  );

  // 详情面板：输入名称回车创建并绑定（同名标签直接复用）。
  const createTagForBook = useCallback(
    async (bookId: string, name: string) => {
      const trimmed = name.trim();
      const existing = tags.find(
        (tag) =>
          tag.name.localeCompare(trimmed, undefined, {
            sensitivity: "base",
          }) === 0,
      );
      if (existing) {
        const current = findBook(bookId)?.tags.map((tag) => tag.id) ?? [];
        if (!current.includes(existing.id)) {
          await setBookTagsFor(bookId, [...current, existing.id]);
        }
        return;
      }
      try {
        const tag = await api.createTag(trimmed);
        const current = findBook(bookId)?.tags.map((item) => item.id) ?? [];
        await api.setBookTags(bookId, [...current, tag.id]);
        patchBook(bookId, (book) => ({
          ...book,
          tags: [...book.tags.filter((item) => item.id !== tag.id), tag],
        }));
        await refreshTags();
      } catch (e) {
        notifyError("create_tag", e);
      }
    },
    [tags, findBook, setBookTagsFor, patchBook, refreshTags],
  );

  const batchFavorite = useCallback(async () => {
    const targets = checkedBooks.filter((book) => !book.isFavorite);
    if (targets.length === 0 || favoriteBusy) return;
    const ids = targets.map((book) => book.id);
    setFavoriteBusy(true);
    try {
      const changed = await api.setBooksFavorite(ids, true);
      for (const book of targets) {
        patchBook(book.id, (item) => ({ ...item, isFavorite: true }));
      }
      toast(
        t("tags.batchFavoriteDone", {
          count: formatNumber(changed),
        }),
      );
    } catch (e) {
      notifyError("set_books_favorite", e);
    } finally {
      setFavoriteBusy(false);
    }
  }, [checkedBooks, favoriteBusy, formatNumber, patchBook, t]);

  const onBatchTagsChanged = useCallback(async () => {
    await Promise.all([reload(debounced), refreshTags()]);
  }, [debounced, refreshTags, reload]);

  const onTagManagerChanged = useCallback(async () => {
    await refreshTags();
    await reload(debounced);
  }, [debounced, refreshTags, reload]);

  const openRelocate = useCallback((book: BookInfo) => {
    setSheetOpen(false);
    setSelectedBook(null);
    setRelocatingBook(book);
  }, []);

  const onCardSelect = useCallback(
    (bookId: string) => {
      const book = findBook(bookId);
      if (!book) return;
      if (book.missing) {
        openRelocate(book);
        return;
      }
      openDetail(book);
    },
    [findBook, openDetail, openRelocate],
  );

  const openReader = useCallback(
    (bookId: string, page?: number) => {
      const book = findBook(bookId);
      if (book?.missing) {
        openRelocate(book);
        return;
      }
      setSheetOpen(false);
      // BookDetailSheet 契约：page 为 1-based 页码，直接映射到 Reader 的 ?page=。
      const suffix =
        typeof page === "number" && Number.isFinite(page)
          ? `?page=${Math.max(1, Math.round(page))}`
          : "";
      nav(`/reader/${encodeURIComponent(bookId)}${suffix}`);
    },
    [findBook, nav, openRelocate],
  );

  const onLoadDemo = useCallback(async () => {
    if (demoLoading) return;
    setDemoLoading(true);
    try {
      const book = await api.importDemoBook();
      recordBreadcrumb("demoImport");
      toast(t("library.demoLoaded", { title: book.title }));
      setDemoLoading(false);
      openReader(book.id);
    } catch (e) {
      toastErr("import_demo_book", e);
      setDemoLoading(false);
    }
  }, [demoLoading, openReader, t]);

  const onRelocated = useCallback(
    (updated: BookInfo) => {
      const previousId = relocatingBook?.id;
      if (previousId) ws.replaceTab(previousId, updated.id);
      setRelocatingBook(null);
      toast(t("relocate.success", { title: updated.title }));
      void reload(debounced);
      // 重定位是用户显式动作：直接进入阅读器，后端已保留原进度。
      nav(`/reader/${encodeURIComponent(updated.id)}`);
    },
    [debounced, nav, reload, relocatingBook, t, ws],
  );

  // 书库粘贴直达：合法 http(s)/tg 链接无需先找到地址栏。
  const pasteBusyRef = useRef(false);
  const openPastedLink = useCallback(
    async (link: string) => {
      if (pasteBusyRef.current) return;
      if (isTelegramChannelRoot(link)) {
        recordBreadcrumb("onlineRead");
        nav(`/browser?url=${encodeURIComponent(link)}`);
        return;
      }
      if (!isOnlineEnabled()) {
        toast(translate("browser.directDisabled"), {
          label: translate("common.enableNow"),
          onAction: () => {
            void enableOnlineDirect();
          },
        });
        return;
      }
      pasteBusyRef.current = true;
      try {
        const book = await api.resolveOnlineUrl(link);
        recordBreadcrumb("onlineRead");
        toast(translate("browser.toastResolved", { title: book.title }));
        nav(`/reader/${encodeURIComponent(book.id)}`);
      } catch (e) {
        if (isFeatureDisabledError(e)) {
          toast(translate("error.featureDisabled"), {
            label: translate("common.enableNow"),
            onAction: () => {
              void enableOnlineDirect();
            },
          });
        } else {
          toastErr("resolve_online_url", e);
        }
      } finally {
        pasteBusyRef.current = false;
      }
    },
    [nav],
  );

  useEffect(() => {
    if (safeMode) return;
    const onPaste = (event: ClipboardEvent) => {
      // 输入态与浮层内粘贴保持原生行为，绝不抢用户输入。
      if (
        isEditableElement(document.activeElement) ||
        isEditableElement(event.target)
      ) {
        return;
      }
      if (
        sheetOpen ||
        selectMode ||
        ctxMenu !== null ||
        confirmDelete !== null ||
        relocatingBook !== null ||
        opdsOpen
      ) {
        return;
      }
      const link = pastedLink(
        event.clipboardData?.getData("text/plain") ?? "",
      );
      if (!link) return;
      event.preventDefault();
      void openPastedLink(link);
    };
    window.addEventListener("paste", onPaste);
    return () => window.removeEventListener("paste", onPaste);
  }, [
    confirmDelete,
    ctxMenu,
    openPastedLink,
    opdsOpen,
    relocatingBook,
    safeMode,
    selectMode,
    sheetOpen,
  ]);

  // 切换阅读状态胶囊时回到列表顶部，避免沿用上一筛选的窗口偏移。
  useEffect(() => {
    setScroll((prev) => (prev.top === 0 ? prev : { ...prev, top: 0 }));
    let node: HTMLElement | null = gridRef.current?.parentElement ?? null;
    while (node) {
      const overflowY = getComputedStyle(node).overflowY;
      if (overflowY === "auto" || overflowY === "scroll") {
        node.scrollTo({ top: 0 });
        break;
      }
      node = node.parentElement;
    }
  }, [readingFilter, favoriteOnly, tagFilter, sortMode]);

  const toggleCheck = useCallback((bookId: string) => {
    setCheckedIds((prev) => {
      const next = new Set(prev);
      if (next.has(bookId)) next.delete(bookId);
      else next.add(bookId);
      return next;
    });
  }, []);

  const exitSelectMode = useCallback(() => {
    setSelectMode(false);
    setCheckedIds(new Set());
  }, []);

  const toggleSelectMode = useCallback(() => {
    if (selectMode) {
      exitSelectMode();
      return;
    }
    setSheetOpen(false);
    setSelectMode(true);
  }, [selectMode, exitSelectMode]);

  // 添加文件：文件对话框（zip / cbz / pdf 多选）→ 每个压缩包或 PDF = 一本书。
  const onAddFiles = useCallback(async () => {
    try {
      const picked = await openDialog({
        multiple: true,
        title: translate("import.filesTitle"),
        filters: [
          {
            name: translate("import.filesFilter"),
            extensions: ["zip", "cbz", "rar", "cbr", "pdf"].filter(
              (ext) => ext !== "pdf" || isFeatureEnabled("pdf"),
            ),
          },
        ],
      });
      const paths =
        typeof picked === "string"
          ? [picked]
          : Array.isArray(picked)
            ? picked
            : [];
      if (paths.length > 0) recordBreadcrumb("archiveImport");
      await importPaths(paths);
    } catch {
      toast(translate("import.pickerUnavailable"));
    }
  }, [importPaths]);

  // 添加文件夹：目录对话框（可多选）→ 选中的文件夹内容构成一本书。
  const onAddFolder = useCallback(async () => {
    try {
      const picked = await openDialog({
        directory: true,
        multiple: true,
        title: translate("import.folderTitle"),
      });
      const paths =
        typeof picked === "string"
          ? [picked]
          : Array.isArray(picked)
            ? picked
            : [];
      if (paths.length > 0) recordBreadcrumb("folderImport");
      await importPaths(paths);
    } catch {
      toast(translate("import.folderPickerUnavailable"));
    }
  }, [importPaths]);

  /* ---------- 移除记录 / 删除源文件（语义与旧版完全一致） ---------- */
  const doRemove = useCallback(
    async (ids: string[]) => {
      if (ids.length === 0) return;
      try {
        const result = await api.removeBooks(ids, false);
        toast(
          translate("library.removed", {
            count: formatNumber(result.removed),
          }),
        );
        if (selectedBook && ids.includes(selectedBook.id)) {
          setSheetOpen(false);
          setSelectedBook(null);
        }
        setCheckedIds(new Set());
        await reload(debounced);
      } catch (e) {
        notifyError("remove_books", e);
      }
    },
    [debounced, formatNumber, reload, selectedBook],
  );

  const onRemoveMissing = useCallback(
    (book: BookInfo) => {
      setRelocatingBook(null);
      void doRemove([book.id]);
    },
    [doRemove],
  );

  const doDelete = useCallback(
    async (targets: BookInfo[]) => {
      if (targets.length === 0) return;
      const ids = targets.map((book) => book.id);
      const onlineCount = targets.filter(
        (book) => book.sourceType !== "local",
      ).length;
      const localCount = targets.length - onlineCount;
      try {
        const result = await api.removeBooks(ids, true);
        if (result.errors.length > 0) {
          notifyError("remove_books", result.errors[0]);
        }
        if (onlineCount > 0 && localCount === 0) {
          toast(
            translate("library.deletedOnlineOnly", {
              count: formatNumber(onlineCount),
            }),
          );
        } else if (onlineCount > 0) {
          toast(
            translate("library.deletedMixed", {
              files: formatNumber(result.deletedFiles),
              count: formatNumber(onlineCount),
            }),
          );
        } else {
          toast(
            result.deletedFiles > 0
              ? translate("library.deletedLocal", {
                  files: formatNumber(result.deletedFiles),
                })
              : translate("library.deletedNone"),
          );
        }
        if (selectedBook && ids.includes(selectedBook.id)) {
          setSheetOpen(false);
          setSelectedBook(null);
        }
        setCheckedIds(new Set());
        await reload(debounced);
      } catch (e) {
        notifyError("remove_books", e);
      }
    },
    [debounced, formatNumber, reload, selectedBook],
  );

  const doDeleteConfirmed = useCallback(async () => {
    const targets = confirmDelete;
    setConfirmDelete(null);
    if (!targets || targets.length === 0) return;
    await doDelete(targets);
  }, [confirmDelete, doDelete]);

  const ctxBook = ctxMenu
    ? books.find((book) => book.id === ctxMenu.bookId) ??
      allBooks.find((book) => book.id === ctxMenu.bookId) ??
      null
    : null;

  const deleteTargets = confirmDelete;
  const deletePages =
    deleteTargets?.reduce((total, book) => total + book.pageCount, 0) ?? 0;
  const deleteLocal =
    deleteTargets?.filter((book) => book.sourceType === "local") ?? [];
  const deleteOnline =
    deleteTargets?.filter((book) => book.sourceType !== "local") ?? [];
  const deleteMixed = deleteLocal.length > 0 && deleteOnline.length > 0;

  const totalBooks = safeMode
    ? accessibleAllBooks.length
    : dash?.totalBooks ?? stats?.totalBooks ?? allBooks.length;
  const readingCount = dash?.reading ?? 0;
  const todayPages = dash?.todayPages ?? 0;
  const emptyMessage =
    debounced.length > 0
      ? t("library.emptySearch")
      : favoriteOnly || tagFilter !== null
        ? t("tags.filterEmpty")
        : readingFilter !== "all"
          ? t("library.emptyReadingFilter")
          : sourceFilter !== "all"
            ? t("library.emptyFilter")
            : t("library.emptyLibrary");

  return (
    <div className="mx-auto w-full min-w-0 max-w-[1500px] px-5 pb-24 pt-4 sm:px-8">
      <header className="flex w-full min-w-0 flex-col gap-5">
        {safeMode ? (
          <div
            role="status"
            className="flex items-start gap-3 rounded-2xl border border-border bg-secondary px-4 py-3 shadow-hard-sm"
          >
            <span className="grid size-8 shrink-0 place-items-center rounded-full border border-border bg-warning text-background shadow-hard-sm">
              <ShieldCheck className="size-4" aria-hidden />
            </span>
            <div className="min-w-0">
              <p className="text-sm font-extrabold">{t("safeMode.libraryNoticeTitle")}</p>
              <p className="mt-0.5 text-xs leading-relaxed text-muted-foreground">
                {t("safeMode.libraryNoticeBody")}
              </p>
            </div>
          </div>
        ) : null}
        <div className="flex w-full min-w-0 flex-col gap-4 lg:flex-row lg:items-end lg:justify-between">
          <div className="min-w-0">
            <h1 className="text-3xl font-extrabold tracking-tight text-foreground sm:text-4xl">
              {t("nav.library")}
            </h1>
            <p className="mt-1.5 text-sm tabular-nums text-muted-foreground">
              {t("library.summary", {
                total: formatNumber(totalBooks),
                reading: formatNumber(readingCount),
                today: formatNumber(todayPages),
              })}
            </p>
          </div>

          <div className="flex min-w-0 max-w-full flex-wrap items-center gap-2">
            {/* 本地导入唯一入口对：导入文件夹 / 导入压缩包（另支持整窗拖拽）。 */}
            <Button
              variant="pill-primary"
              size="pill"
              onClick={() => void onAddFolder()}
              title={t("library.addFolderTitle")}
              disabled={importing !== null}
            >
              <FolderPlus />
              {t("library.addFolder")}
            </Button>
            <Button
              variant="pill"
              size="pill"
              onClick={() => void onAddFiles()}
              title={t("library.addBooksTitle")}
              disabled={importing !== null}
            >
              <Plus />
              {t("library.addBooks")}
            </Button>
            {!safeMode ? (
              <Button
                variant="pill"
                size="pill"
                onClick={() => setOpdsOpen(true)}
                title={t("opds.libraryButtonTitle")}
                data-testid="opds-open"
              >
                <Cloud />
                {t("opds.libraryButton")}
                {!opdsEnabled ? (
                  <Badge variant="muted" className="ml-1 whitespace-nowrap">
                    {t("common.disabled")}
                  </Badge>
                ) : null}
              </Button>
            ) : null}
            <Button
              variant={selectMode ? "pill-primary" : "pill"}
              size="pill"
              onClick={toggleSelectMode}
              aria-pressed={selectMode}
              title={t("library.manageTitle")}
            >
              {selectMode ? <Check /> : <ListChecks />}
              {selectMode ? t("library.done") : t("library.manage")}
            </Button>
          </div>
        </div>

        <LibrarySearch
          value={query}
          onChange={setQuery}
          onCommit={commitSearch}
        />
      </header>

      <div className="mt-4 flex items-start gap-2">
        <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2">
          <LibraryFilters
            sourceFilter={sourceFilter}
            onSourceFilterChange={setSourceFilter}
            readingFilter={readingFilter}
            onReadingFilterChange={setReadingFilter}
            groupSeries={groupSeries}
            onGroupSeriesChange={setGroupSeries}
            sortMode={sortMode}
            onSortModeChange={setSortMode}
            favoriteOnly={favoriteOnly}
            onFavoriteOnlyChange={setFavoriteOnly}
            tags={tags}
            tagId={tagFilter}
            onTagIdChange={setTagFilter}
            onManageTags={() => setTagManagerOpen(true)}
          />
        </div>
        <div className="ml-auto flex shrink-0 items-center gap-2 pt-2 text-xs text-muted-foreground">
          {loading ? (
            <Loader2 className="size-3.5 animate-spin" aria-hidden />
          ) : null}
          <span className="whitespace-nowrap tabular-nums" aria-live="polite">
            {groupSeries
              ? t(
                  displayBooks.length === 1
                    ? "library.countGroupsOne"
                    : "library.countGroups",
                  { count: formatNumber(displayBooks.length) },
                )
              : t(
                  displayBooks.length === 1
                    ? "library.countBooksOne"
                    : "library.countBooks",
                  { count: formatNumber(displayBooks.length) },
                )}
          </span>
        </div>
      </div>

      <section className="mt-6" aria-busy={loading}>
        {loadError !== null ? (
          <ErrorState
            message={t("library.loadFailed", {
              error: loadError || t("common.error"),
            })}
            onRetry={() => void reload(debounced)}
          />
        ) : loading && books.length === 0 ? (
          <LibrarySkeleton />
        ) : visibleBooks.length === 0 ? (
          <div className="rounded-2xl border border-dashed border-border bg-card/60 px-6 py-10 text-center shadow-hard-sm">
            <PixelPet mode="empty" message={emptyMessage} />
            {/* 空状态不再重复渲染导入按钮：顶栏右侧是唯一导入入口。
                内置演示漫画不占用导入入口配额，点击后直接进入阅读器。 */}
            {books.length === 0 && query.trim() === "" ? (
              <Button
                type="button"
                variant="pill-primary"
                size="pill-sm"
                className="mt-4 whitespace-nowrap"
                data-testid="load-demo-book"
                disabled={demoLoading}
                onClick={() => void onLoadDemo()}
              >
                {demoLoading ? (
                  <Loader2 className="animate-spin" />
                ) : (
                  <BookOpen />
                )}
                {demoLoading
                  ? t("library.demoLoading")
                  : t("library.demoButton")}
              </Button>
            ) : null}
            <p className="mt-4 text-xs text-muted-foreground">
              {t("library.dragHint")}
            </p>
          </div>
        ) : (
          <>
            <div
              ref={gridRef}
              className="grid grid-cols-2 gap-4 sm:grid-cols-3 md:grid-cols-4 xl:grid-cols-5 2xl:grid-cols-6"
            >
              {start > 0 && (
                <div
                  data-window-spacer
                  aria-hidden
                  style={{
                    gridColumn: "1 / -1",
                    height: start * metrics.rowHeight,
                  }}
                />
              )}
              {windowedBooks.map(({ book, seriesCount }) => (
                <BookCard
                  key={book.id}
                  book={book}
                  seriesCount={seriesCount}
                  selectMode={selectMode}
                  checked={checkedIds.has(book.id)}
                  onToggleCheck={toggleCheck}
                  onContextMenu={(e, bookId) => {
                    e.preventDefault();
                    setCtxMenu({ x: e.clientX, y: e.clientY, bookId });
                  }}
                  onSelect={onCardSelect}
                  onOpen={openReader}
                  onMissing={(bookId) => {
                    const book = findBook(bookId);
                    if (book) openRelocate(book);
                  }}
                  onToggleFavorite={(bookId, favorite) => {
                    void toggleFavorite(bookId, favorite);
                  }}
                  deferSelect
                />
              ))}
              {end < rowCount && (
                <div
                  data-window-spacer
                  aria-hidden
                  style={{
                    gridColumn: "1 / -1",
                    height: (rowCount - end) * metrics.rowHeight,
                  }}
                />
              )}
            </div>
            {hasMore && (
              <div className="mt-6 flex justify-center">
                <Button
                  variant="pill"
                  size="pill"
                  disabled={loadingMore}
                  onClick={() => void loadNextPage()}
                >
                  <Plus />
                  {t("library.loadMore", {
                    count: formatNumber(PAGE_SIZE),
                  })}
                </Button>
              </div>
            )}
            <div ref={loadMoreRef} className="h-px w-full" aria-hidden />
            {!selectMode && (
              <p className="mt-4 text-xs text-muted-foreground">
                {t("library.cardHint")}
              </p>
            )}
          </>
        )}
      </section>

      {selectMode && !batchTagOpen && (
        <LibrarySelectionBar
          count={checkedBooks.length}
          deleteLabel={batchDeleteLabel}
          onRemove={() =>
            void doRemove(checkedBooks.map((book) => book.id))
          }
          onDelete={() => setConfirmDelete(checkedBooks)}
          onCancel={exitSelectMode}
          onFavorite={() => void batchFavorite()}
          onTag={() => setBatchTagOpen(true)}
          favoriteBusy={favoriteBusy}
        />
      )}

      {ctxMenu && ctxBook && (
        <ContextMenu
          x={ctxMenu.x}
          y={ctxMenu.y}
          onClose={() => setCtxMenu(null)}
          items={[
            {
              id: "details",
              label: t("menu.details"),
              icon: <BookOpen />,
              onSelect: () => openDetail(ctxBook),
            },
            {
              id: "open",
              label: ctxBook.missing
                ? t("relocate.choose")
                : t("menu.continue"),
              icon: <BookMarked />,
              onSelect: () =>
                ctxBook.missing
                  ? openRelocate(ctxBook)
                  : openReader(ctxBook.id),
            },
            {
              id: "remove",
              label: t("menu.remove"),
              icon: <BookX />,
              onSelect: () => void doRemove([ctxBook.id]),
            },
            {
              id: "delete",
              label:
                ctxBook.sourceType === "local"
                  ? t("menu.deleteLocal")
                  : t("menu.deleteOnline"),
              danger: true,
              icon: <Trash2 />,
              onSelect: () => setConfirmDelete([ctxBook]),
            },
          ]}
        />
      )}

      {/* 删除源文件 / 彻底移除：二次确认，路径与文件名均已脱敏。 */}
      {deleteTargets && deleteTargets.length > 0 && (
        <ConfirmDialog
          title={t(
            deleteMixed
              ? "confirm.titleMixed"
              : deleteOnline.length > 0
                ? "confirm.titleOnline"
                : "confirm.titleLocal",
            {
              count: formatNumber(deleteTargets.length),
              pages: formatNumber(deletePages),
            },
          )}
          message={
            deleteMixed
              ? t("confirm.messageMixed", {
                  local: formatNumber(deleteLocal.length),
                  online: formatNumber(deleteOnline.length),
                })
              : deleteOnline.length > 0
                ? t("confirm.messageOnline")
                : t("confirm.messageLocal")
          }
          // 隐私：在线清单 URL 可能带临时 query token / hash / userinfo，
          // 复用 sourceDisplay 的脱敏结果，确认框不直出 b.path。
          paths={deleteTargets.map((book) => {
            const source = sourceDisplay(book);
            return t("confirm.pathLine", {
              source: t(
                source.kind === "local" ? "source.local" : "source.url",
              ),
              name: source.text,
              pages: formatNumber(book.pageCount),
            });
          })}
          confirmText={t(
            deleteMixed
              ? "confirm.confirmMixed"
              : deleteOnline.length > 0
                ? "confirm.confirmOnline"
                : "confirm.confirmLocal",
          )}
          onConfirm={() => void doDeleteConfirmed()}
          onCancel={() => setConfirmDelete(null)}
        />
      )}

      <BookDetailSheet
        book={sheetBook}
        open={sheetOpen}
        onOpenChange={setSheetOpen}
        seriesBooks={detailSeriesBooks}
        onRead={(book, page) => openReader(book.id, page)}
        onRemove={(book) => void doRemove([book.id])}
        onRelocate={openRelocate}
        // Destructive source deletion goes through the shared confirm dialog.
        onDelete={(book) => setConfirmDelete([book])}
        allTags={tags}
        onSetBookTags={(bookId, tagIds) => void setBookTagsFor(bookId, tagIds)}
        onCreateTagForBook={(bookId, name) =>
          void createTagForBook(bookId, name)
        }
        onManageTags={() => {
          setSheetOpen(false);
          setTagManagerOpen(true);
        }}
      />

      <RelocateDialog
        book={relocatingBook}
        open={relocatingBook !== null}
        onOpenChange={(next) => {
          if (!next) setRelocatingBook(null);
        }}
        onRelocated={onRelocated}
        onRemove={onRemoveMissing}
      />

      <OpdsBrowserDialog
        open={opdsOpen}
        onOpenChange={setOpdsOpen}
        onOpenBook={(book) => openReader(book.id)}
        onGoSettings={() => nav("/settings?tab=network")}
      />

      <TagManagerDialog
        open={tagManagerOpen}
        onOpenChange={setTagManagerOpen}
        tags={tags}
        onChanged={onTagManagerChanged}
      />

      <BatchTagDialog
        open={batchTagOpen}
        onOpenChange={setBatchTagOpen}
        bookIds={checkedBooks.map((book) => book.id)}
        tags={tags}
        onChanged={onBatchTagsChanged}
      />

    </div>
  );
}
