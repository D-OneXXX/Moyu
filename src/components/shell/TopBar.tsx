import { NavLink, useNavigate } from "react-router-dom";
import {
  Globe2,
  LibraryBig,
  Moon,
  Play,
  Settings2,
  Sun,
} from "lucide-react";
import type { BookInfo } from "@/lib/tauri";
import { cn } from "@/lib/utils";
import { platformKind } from "@/lib/platform";
import { useI18n } from "@/i18n";
import { useTheme } from "@/features/theme/ThemeProvider";
import { useSafeMode } from "@/features/safeMode/SafeModeContext";
import BrandLogo from "./BrandLogo";
import StatusPill from "./StatusPill";
import SafeModePill from "./SafeModePill";
import { WindowControls } from "./WindowControls";

interface TopBarProps {
  lastRead: BookInfo | null;
  onlineProxy: string | null;
  onlineOn: boolean;
  browserEnabled: boolean;
  settingsReady: boolean;
  settingsError: boolean;
  libraryBadge: number;
  onClearLibraryBadge: () => void;
}

const navItem =
  "relative inline-flex h-9 items-center gap-2 rounded-full border border-transparent px-3.5 text-[13px] font-semibold outline-none transition-[background-color,color,box-shadow,transform] duration-150 focus-visible:ring-2 focus-visible:ring-foreground focus-visible:ring-offset-2 focus-visible:ring-offset-background sm:px-4";

const navIdle = "text-muted-foreground hover:bg-accent hover:text-foreground";
const navActive =
  "border border-border bg-primary text-primary-foreground shadow-hard-sm";

export default function TopBar({
  lastRead,
  onlineProxy,
  onlineOn,
  browserEnabled,
  settingsReady,
  settingsError,
  libraryBadge,
  onClearLibraryBadge,
}: TopBarProps) {
  const nav = useNavigate();
  const { t } = useI18n();
  const { active: safeMode } = useSafeMode();
  const { mode, resolved, cycleTheme } = useTheme();
  const themeName = resolved === "dark" ? t("theme.dark") : t("theme.light");
  const themeTitle =
    mode === "system"
      ? t("theme.currentSystem", { theme: themeName })
      : t("theme.current", { theme: themeName });
  // macOS 使用系统交通灯（红黄绿）覆盖在自绘标题栏上，左侧需留出避让区，
  // 并且不再渲染自绘的窗口按钮。
  const isMac = platformKind() === "mac";

  return (
    <header
      data-tauri-drag-region
      className={cn(
        "relative z-40 flex h-16 w-full shrink-0 items-center",
        isMac ? "pl-20 pr-3 sm:pr-5" : "px-3 sm:px-5",
      )}
    >
      <div className="absolute inset-0" data-tauri-drag-region />

      <div className="pointer-events-none relative z-10 flex w-full min-w-0 items-center gap-2 sm:gap-3">
        <NavLink
          to="/"
          end
          onClick={onClearLibraryBadge}
          className="pointer-events-auto shrink-0 rounded-2xl outline-none focus-visible:ring-2 focus-visible:ring-foreground focus-visible:ring-offset-2 focus-visible:ring-offset-background"
          aria-label={t("nav.brand")}
        >
          <BrandLogo />
        </NavLink>

        <nav
          aria-label={t("nav.main")}
          className="pointer-events-auto mx-auto flex shrink-0 items-center gap-0.5 rounded-full border border-border bg-card p-1 shadow-hard"
        >
          <NavLink
            to="/"
            end
            onClick={onClearLibraryBadge}
            title={t("nav.library")}
            aria-label={t("nav.library")}
            className={({ isActive }) =>
              cn(navItem, isActive ? navActive : navIdle)
            }
          >
            <LibraryBig className="size-4 shrink-0" />
            <span className="hidden whitespace-nowrap lg:inline">
              {t("nav.library")}
            </span>
            {libraryBadge > 0 && (
              <span className="absolute -right-1 -top-1 grid min-w-4 place-items-center rounded-full border border-border bg-foreground px-1 py-0.5 text-[9px] font-bold leading-none text-background">
                {libraryBadge > 99 ? "99+" : libraryBadge}
              </span>
            )}
          </NavLink>

          <button
            type="button"
            className={cn(navItem, navIdle, "disabled:opacity-35")}
            disabled={!lastRead}
            title={
              lastRead
                ? t("nav.continueTitle", { title: lastRead.title })
                : t("nav.continueEmpty")
            }
            aria-label={
              lastRead
                ? t("nav.continueTitle", { title: lastRead.title })
                : t("nav.continueEmpty")
            }
            onClick={() =>
              lastRead && nav(`/reader/${encodeURIComponent(lastRead.id)}`)
            }
          >
            <Play className="size-4 shrink-0" />
            <span className="hidden whitespace-nowrap lg:inline">
              {t("nav.continue")}
            </span>
          </button>

          {!safeMode && (
            <NavLink
              to="/browser"
              title={
                browserEnabled
                  ? t("nav.browser")
                  : `${t("nav.browser")} · ${t("common.disabled")}`
              }
              aria-label={
                browserEnabled
                  ? t("nav.browser")
                  : `${t("nav.browser")} · ${t("common.disabled")}`
              }
              data-feature-disabled={browserEnabled ? undefined : "true"}
              className={({ isActive }) =>
                cn(
                  navItem,
                  isActive ? navActive : navIdle,
                  !browserEnabled && "opacity-60",
                )
              }
            >
              <Globe2 className="size-4 shrink-0" />
              <span className="hidden whitespace-nowrap lg:inline">
                {t("nav.browser")}
              </span>
            </NavLink>
          )}

          <NavLink
            to="/settings"
            title={t("nav.settings")}
            aria-label={t("nav.settings")}
            className={({ isActive }) =>
              cn(navItem, isActive ? navActive : navIdle)
            }
          >
            <Settings2 className="size-4 shrink-0" />
            <span className="hidden whitespace-nowrap lg:inline">
              {t("nav.settings")}
            </span>
          </NavLink>
        </nav>

        <div className="pointer-events-auto flex shrink-0 items-center gap-1.5">
          {safeMode ? (
            <SafeModePill />
          ) : (
            <StatusPill
              onlineProxy={onlineProxy}
              onlineOn={onlineOn}
              settingsReady={settingsReady}
              settingsError={settingsError}
            />
          )}
          <button
            type="button"
            className="grid size-8 place-items-center rounded-full text-muted-foreground outline-none transition-colors hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-foreground focus-visible:ring-offset-2 focus-visible:ring-offset-background"
            onClick={cycleTheme}
            title={themeTitle}
            aria-label={t("theme.toggle")}
          >
            {resolved === "dark" ? (
              <Sun className="size-4" />
            ) : (
              <Moon className="size-4" />
            )}
          </button>
          <div className="mx-0.5 h-6 w-px bg-border/25" />
          {!isMac && <WindowControls />}
        </div>
      </div>
    </header>
  );
}
