import ScrollText from "lucide-react/dist/esm/icons/scroll-text";
import Settings from "lucide-react/dist/esm/icons/settings";
import User from "lucide-react/dist/esm/icons/user";
import X from "lucide-react/dist/esm/icons/x";
import RefreshCw from "lucide-react/dist/esm/icons/refresh-cw";
import { useEffect, useState } from "react";
import type { RateLimitSnapshot } from "../../../types";
import {
  MenuTrigger,
  PopoverSurface,
} from "../../design-system/components/popover/PopoverPrimitives";
import { useMenuController } from "../hooks/useMenuController";
import { controllerUsageStatus, getUsageLabels, usageRefreshStatus, usageResetTime } from "../utils/usageLabels";

type SidebarBottomRailProps = {
  rateLimits: RateLimitSnapshot | null;
  usageShowRemaining: boolean;
  onRefreshUsage?: () => void;
  onOpenSettings: () => void;
  onOpenDebug: () => void;
  showDebugButton: boolean;
  showAccountSwitcher: boolean;
  accountLabel: string;
  accountActionLabel: string;
  accountDisabled: boolean;
  accountSwitching: boolean;
  accountCancelDisabled: boolean;
  onSwitchAccount: () => void;
  onCancelSwitchAccount: () => void;
};

type UsageRowProps = {
  label: string;
  percent: number | null;
  resetAt?: number | null;
  now: number;
  usageMode: string;
};

function UsageRow({ label, percent, resetAt, now, usageMode }: UsageRowProps) {
  const reset = usageResetTime(resetAt);
  const minutes = reset === null ? null : Math.ceil((reset - now) / 60_000);
  const hours = minutes === null ? 0 : Math.floor(minutes / 60);
  const days = Math.floor(hours / 24);
  let countdown = "";
  if (minutes !== null) {
    countdown = minutes <= 0 ? "Reset due" : `Resets in ${days ? `${days}d ` : ""}${hours ? `${hours % 24}h ` : ""}${minutes % 60}m`;
  }
  return (
    <div className="sidebar-usage-row">
      <div className="sidebar-usage-row-head">
        <span className="sidebar-usage-name">{label}</span>
        <span className="sidebar-usage-value">
          {percent === null ? "--" : `${percent}%`}
        </span>
      </div>
      <div className="sidebar-usage-bar" role={percent === null ? undefined : "progressbar"} aria-label={`${label} usage ${usageMode.toLowerCase()}`} aria-valuenow={percent ?? undefined}>
        <span className="sidebar-usage-bar-fill" style={{ width: `${percent ?? 0}%` }} />
      </div>
      {reset !== null && <div className="sidebar-usage-reset" title={new Date(reset).toLocaleString()}>{countdown}</div>}
    </div>
  );
}

export function SidebarBottomRail({
  rateLimits,
  usageShowRemaining,
  onRefreshUsage,
  onOpenSettings,
  onOpenDebug,
  showDebugButton,
  showAccountSwitcher,
  accountLabel,
  accountActionLabel,
  accountDisabled,
  accountSwitching,
  accountCancelDisabled,
  onSwitchAccount,
  onCancelSwitchAccount,
}: SidebarBottomRailProps) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!rateLimits) return;
    const timer = window.setInterval(() => setNow(Date.now()), 1_000);
    return () => window.clearInterval(timer);
  }, [rateLimits]);
  const { sessionPercent, weeklyPercent, creditsLabel, showWeekly } =
    getUsageLabels(rateLimits, usageShowRemaining);
  const { status, stale, verified, lastRefresh } = usageRefreshStatus(rateLimits, now);
  const runStatus = controllerUsageStatus(rateLimits);
  const mode = usageShowRemaining ? "Remaining" : "Used";
  const planType = rateLimits?.planType;
  const workspace = !verified ? "Workspace unverified" : rateLimits?.workspaceName ||
    (planType === "team" || planType === "business" ? "Business workspace" : "ChatGPT workspace");
  const accountMenu = useMenuController();
  const {
    isOpen: accountMenuOpen,
    containerRef: accountMenuRef,
    close: closeAccountMenu,
    toggle: toggleAccountMenu,
  } = accountMenu;

  useEffect(() => {
    if (!showAccountSwitcher) {
      closeAccountMenu();
    }
  }, [closeAccountMenu, showAccountSwitcher]);

  return (
    <div className="sidebar-bottom-rail">
      <div className="sidebar-usage-panel" data-stale={stale || !verified}>
        <div className="sidebar-usage-header">
          <div className="sidebar-usage-kicker">Usage · {mode}</div>
          {creditsLabel && <div className="sidebar-usage-credits">{creditsLabel}</div>}
          <button type="button" className="ghost sidebar-usage-refresh" onClick={onRefreshUsage} disabled={!onRefreshUsage} aria-label="Refresh Codex usage" title="Refresh Codex usage">
            <RefreshCw size={13} aria-hidden />
          </button>
        </div>
        {rateLimits && <div className="sidebar-usage-workspace" title={workspace}>
          {workspace}{rateLimits.controllerScope ? " · Autonomous run" : runStatus ? " · Browsing workspace" : ""}
        </div>}
        {verified && rateLimits?.accountEmail && (
          <div className="sidebar-usage-workspace" title={rateLimits.accountEmail}>{rateLimits.accountEmail}</div>
        )}
        <div className="sidebar-usage-list">
          <UsageRow
            label={rateLimits?.primary?.windowDurationMins === 300 ? "5-hour" : "Session"}
            percent={sessionPercent}
            now={now}
            resetAt={rateLimits?.primary?.resetsAt}
            usageMode={mode}
          />
          {showWeekly && (
            <UsageRow
              label="Weekly"
              percent={weeklyPercent}
              now={now}
              resetAt={rateLimits?.secondary?.resetsAt}
              usageMode={mode}
            />
          )}
        </div>
        <div className="sidebar-usage-reset" title={lastRefresh?.toLocaleString()}>{status}</div>
        {runStatus && <div className="sidebar-usage-reset">{runStatus}</div>}
      </div>
      <div
        className={`sidebar-bottom-actions${showAccountSwitcher ? "" : " is-compact"}`}
      >
        {showAccountSwitcher && (
          <div className="sidebar-account-menu" ref={accountMenuRef}>
            <MenuTrigger
              isOpen={accountMenuOpen}
              popupRole="dialog"
              className="ghost sidebar-labeled-button sidebar-account-trigger"
              activeClassName="is-open"
              onClick={toggleAccountMenu}
              aria-label="Account"
              title={accountLabel}
            >
              <span className="sidebar-account-trigger-content">
                <span className="sidebar-account-avatar" aria-hidden>
                  <User size={12} aria-hidden />
                </span>
                <span className="sidebar-account-trigger-label">{accountLabel}</span>
              </span>
            </MenuTrigger>
            {accountMenuOpen && (
              <PopoverSurface className="sidebar-account-popover" role="dialog">
                <div className="sidebar-account-title">Account</div>
                <div className="sidebar-account-value">{accountLabel}</div>
                <div className="sidebar-account-actions-row">
                  <button
                    type="button"
                    className="primary sidebar-account-action"
                    onClick={onSwitchAccount}
                    disabled={accountDisabled}
                    aria-busy={accountSwitching}
                  >
                    <span className="sidebar-account-action-content">
                      {accountSwitching && (
                        <span className="sidebar-account-spinner" aria-hidden />
                      )}
                      <span>{accountActionLabel}</span>
                    </span>
                  </button>
                  {accountSwitching && (
                    <button
                      type="button"
                      className="secondary sidebar-account-cancel"
                      onClick={onCancelSwitchAccount}
                      disabled={accountCancelDisabled}
                      aria-label="Cancel account switch"
                      title="Cancel"
                    >
                      <X size={12} aria-hidden />
                    </button>
                  )}
                </div>
              </PopoverSurface>
            )}
          </div>
        )}
        <div className="sidebar-utility-actions">
            <button
              className="ghost sidebar-labeled-button sidebar-utility-button"
              type="button"
              onClick={onOpenSettings}
              aria-label="Open settings"
            >
              <span className="sidebar-labeled-button-icon" aria-hidden>
                <Settings size={14} aria-hidden />
              </span>
              <span>Settings</span>
            </button>
          {showDebugButton && (
            <button
              className="ghost sidebar-utility-button"
              type="button"
              onClick={onOpenDebug}
              aria-label="Open debug log"
            >
              <ScrollText size={14} aria-hidden />
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
