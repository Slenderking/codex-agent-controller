import { useEffect, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { getAppBuildType, getAppExecutablePath, type AppBuildType } from "@services/tauri";
import { SettingsSection } from "@/features/design-system/components/settings/SettingsPrimitives";

export function SettingsAboutSection() {
  const [appBuildType, setAppBuildType] = useState<AppBuildType | "unknown">("unknown");
  const [version, setVersion] = useState(__APP_VERSION__);
  const [executablePath, setExecutablePath] = useState<string | null>(null);
  useEffect(() => {
    let active = true;
    void getAppBuildType().then((value) => {
      if (active) setAppBuildType(value);
    }).catch(() => {});
    void getVersion().then((value) => {
      if (active) setVersion(value);
    }).catch(() => {});
    void getAppExecutablePath().then((value) => {
      if (active) setExecutablePath(value);
    }).catch(() => {});
    return () => { active = false; };
  }, []);

  const buildDateValue = __APP_BUILD_DATE__.trim();
  const parsedBuildDate = Date.parse(buildDateValue);
  const buildDateLabel = Number.isNaN(parsedBuildDate)
    ? buildDateValue || "unknown"
    : new Date(parsedBuildDate).toLocaleString();

  return (
    <SettingsSection title="About" subtitle="App version and build metadata.">
      <div className="settings-field">
        <div className="settings-help">Version <code>{version}</code></div>
        <div className="settings-help">Build type: <code>{appBuildType}</code></div>
        <div className="settings-help">Branch: <code>{__APP_GIT_BRANCH__ || "unknown"}</code></div>
        <div className="settings-help">Commit <code>{__APP_COMMIT_HASH__ || "unknown"}</code></div>
        <div className="settings-help">Build date: <code>{buildDateLabel}</code></div>
        {executablePath && <div className="settings-help">Running from <code>{executablePath}</code></div>}
      </div>
      <div className="settings-field">
        <div className="settings-label">App Updates</div>
        <div className="settings-help">Install a new Windows build using the validated installer to update the existing installation. Settings and recovery data are stored separately.</div>
      </div>
    </SettingsSection>
  );
}
