import React from "react";
import { createPortal } from "react-dom";
import {
  checkDesktopUpdate,
  getDesktopAppInfo,
  getDesktopLatestManifestInfo,
  installDesktopUpdateAndRestart,
  isTauriDesktop,
  reinstallDesktopUpdateAndRestart,
  setAvailableDesktopUpdate,
  type DesktopAppInfo,
  type DesktopLatestManifestInfo,
} from "./services/desktopUpdater";

type DesktopUpdateStartupCheckProps = {
  manualCheckNonce: number;
};

type UpdateDialogState =
  | { stage: "hidden" }
  | { stage: "checking"; currentVersion: string }
  | {
      stage: "available";
      version: string;
      currentVersion: string;
      body?: string;
      pubDate?: string;
      isSameVersionRebuild: boolean;
    }
  | {
      stage: "up-to-date";
      appInfo: DesktopAppInfo;
      latestInfo: DesktopLatestManifestInfo | null;
    }
  | {
      stage: "downloading";
      version: string;
      downloaded: number;
      contentLength: number | null;
    }
  | {
      stage: "installing";
      version: string;
    }
  | {
      stage: "error";
      message: string;
    };

const MANUAL_DOWNLOAD_URL = "https://leafserver.work:9443/downloads/log-scope/";

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unitIndex = 0;
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }
  return `${value.toFixed(value >= 100 ? 0 : 1)} ${units[unitIndex]}`;
}

function formatBuildTime(pubDate?: string, buildTimeUnix?: number): string {
  const timestamp = pubDate
    ? Date.parse(pubDate)
    : buildTimeUnix && buildTimeUnix > 0
      ? buildTimeUnix * 1000
      : Number.NaN;
  if (Number.isNaN(timestamp)) {
    return "";
  }
  return new Date(timestamp).toLocaleString([], {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export default function DesktopUpdateStartupCheck({
  manualCheckNonce,
}: DesktopUpdateStartupCheckProps) {
  const [dialogState, setDialogState] = React.useState<UpdateDialogState>({
    stage: "hidden",
  });
  const stageRef = React.useRef<UpdateDialogState["stage"]>("hidden");
  stageRef.current = dialogState.stage;

  // Automatic silent check on app launch; only opens the modal when an update is found.
  React.useEffect(() => {
    let cancelled = false;

    async function runStartupCheck() {
      if (!isTauriDesktop() || import.meta.env.DEV) {
        return;
      }

      try {
        const result = await checkDesktopUpdate();
        if (cancelled) {
          return;
        }
        if (result.status === "available") {
          void setAvailableDesktopUpdate(result.version).catch(() => undefined);
          setDialogState({
            stage: "available",
            version: result.version,
            currentVersion: result.currentVersion,
            body: result.body,
            pubDate: result.pubDate,
            isSameVersionRebuild: Boolean(result.isSameVersionRebuild),
          });
        } else if (result.status === "up-to-date") {
          void setAvailableDesktopUpdate(null).catch(() => undefined);
        }
      } catch (error) {
        console.warn("Startup desktop update check failed:", error);
      }
    }

    void runStartupCheck();
    return () => {
      cancelled = true;
    };
  }, []);

  // Manual check triggered from native menu: Help -> Check for Updates...
  React.useEffect(() => {
    if (manualCheckNonce <= 0) {
      return;
    }
    if (
      stageRef.current === "downloading" ||
      stageRef.current === "installing"
    ) {
      return;
    }

    let cancelled = false;

    async function runManualCheck() {
      if (!isTauriDesktop()) {
        setDialogState({
          stage: "error",
          message: "自动更新仅在 Windows 与 macOS 桌面应用中可用。",
        });
        return;
      }

      setDialogState({ stage: "checking", currentVersion: "" });

      try {
        const [appInfo, result] = await Promise.all([
          getDesktopAppInfo(),
          checkDesktopUpdate(),
        ]);
        if (cancelled) {
          return;
        }

        if (result.status === "available") {
          void setAvailableDesktopUpdate(result.version).catch(() => undefined);
          setDialogState({
            stage: "available",
            version: result.version,
            currentVersion: result.currentVersion,
            body: result.body,
            pubDate: result.pubDate,
            isSameVersionRebuild: Boolean(result.isSameVersionRebuild),
          });
          return;
        }

        if (result.status === "up-to-date") {
          void setAvailableDesktopUpdate(null).catch(() => undefined);
          const latestInfo = await getDesktopLatestManifestInfo().catch(
            () => null,
          );
          if (cancelled) {
            return;
          }
          setDialogState({
            stage: "up-to-date",
            appInfo,
            latestInfo,
          });
          return;
        }

        setDialogState({
          stage: "error",
          message: "当前运行环境不支持自动更新。",
        });
      } catch (error) {
        if (cancelled) {
          return;
        }
        setDialogState({
          stage: "error",
          message: error instanceof Error ? error.message : String(error),
        });
      }
    }

    void runManualCheck();
    return () => {
      cancelled = true;
    };
  }, [manualCheckNonce]);

  const startInstall = React.useCallback(
    async (version: string, forceReinstall: boolean) => {
      setDialogState({
        stage: "downloading",
        version,
        downloaded: 0,
        contentLength: null,
      });

      const onProgress = (progress: {
        stage: "downloading" | "installing";
        downloaded: number;
        contentLength: number | null;
      }) => {
        if (progress.stage === "installing") {
          setDialogState({ stage: "installing", version });
        } else {
          setDialogState({
            stage: "downloading",
            version,
            downloaded: progress.downloaded,
            contentLength: progress.contentLength,
          });
        }
      };

      try {
        if (forceReinstall) {
          await reinstallDesktopUpdateAndRestart(onProgress);
        } else {
          await installDesktopUpdateAndRestart(onProgress);
        }
      } catch (error) {
        setDialogState({
          stage: "error",
          message: error instanceof Error ? error.message : String(error),
        });
      }
    },
    [],
  );

  if (dialogState.stage === "hidden") {
    return null;
  }

  const isClosable =
    dialogState.stage !== "downloading" && dialogState.stage !== "installing";
  const progressPercent =
    dialogState.stage === "downloading" &&
    dialogState.contentLength &&
    dialogState.contentLength > 0
      ? Math.min(
          100,
          Math.round(
            (dialogState.downloaded / dialogState.contentLength) * 100,
          ),
        )
      : null;

  const closeDialog = () => setDialogState({ stage: "hidden" });

  return createPortal(
    <div
      className="modal-overlay"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget && isClosable) {
          closeDialog();
        }
      }}
    >
      <div
        className="modal-content update-dialog"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div className="modal-header">
          <div className="modal-header-left">
            <svg
              className="modal-header-icon"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
            >
              <path d="M21 12a9 9 0 1 1-3.64-7.28" />
              <polyline points="21 3 21 9 15 9" />
            </svg>
            <h2>软件更新</h2>
          </div>
          {isClosable ? (
            <button
              type="button"
              className="modal-close-button"
              onClick={closeDialog}
              title="关闭"
            >
              ×
            </button>
          ) : null}
        </div>

        <div className="update-dialog-body" role="status" aria-live="polite">
          {dialogState.stage === "checking" ? (
            <div className="update-dialog-row">
              <span className="update-spinner" aria-hidden="true" />
              <div>
                <div className="update-dialog-title">正在检查最新版本…</div>
                {dialogState.currentVersion ? (
                  <div className="update-dialog-hint">
                    当前版本 v{dialogState.currentVersion}
                  </div>
                ) : null}
              </div>
            </div>
          ) : null}

          {dialogState.stage === "available" ? (
            <div>
              <div className="update-dialog-title">
                {dialogState.isSameVersionRebuild
                  ? `发现版本 v${dialogState.version} 的更新构建`
                  : `发现新版本 v${dialogState.version}`}
              </div>
              <div className="update-dialog-hint">
                {dialogState.isSameVersionRebuild
                  ? `当前版本 v${dialogState.currentVersion}${
                      dialogState.pubDate
                        ? `，远端构建时间 ${formatBuildTime(dialogState.pubDate)}`
                        : ""
                    }。是否立即覆盖安装并重启？`
                  : `当前版本 v${dialogState.currentVersion}，是否立即下载安装并重启？`}
              </div>
              {dialogState.body ? (
                <div className="update-dialog-hint">{dialogState.body}</div>
              ) : null}
            </div>
          ) : null}

          {dialogState.stage === "up-to-date" ? (
            <div className="update-dialog-row">
              <span
                className="update-dialog-icon update-dialog-icon-ok"
                aria-hidden="true"
              >
                ✓
              </span>
              <div>
                <div className="update-dialog-title">当前已是最新版本</div>
                <div className="update-dialog-hint">
                  当前版本 v{dialogState.appInfo.version}
                  {formatBuildTime(
                    dialogState.appInfo.pubDate,
                    dialogState.appInfo.buildTimeUnix,
                  )
                    ? ` · 本地构建 ${formatBuildTime(
                        dialogState.appInfo.pubDate,
                        dialogState.appInfo.buildTimeUnix,
                      )}`
                    : ""}
                </div>
                {dialogState.latestInfo?.version ? (
                  <div className="update-dialog-hint">
                    远端版本 v{dialogState.latestInfo.version}
                    {formatBuildTime(dialogState.latestInfo.pubDate)
                      ? ` · 构建时间 ${formatBuildTime(dialogState.latestInfo.pubDate)}`
                      : ""}
                  </div>
                ) : null}
              </div>
            </div>
          ) : null}

          {dialogState.stage === "downloading" ? (
            <div>
              <div className="update-dialog-title">
                正在下载 v{dialogState.version}
              </div>
              <div className="update-progress-track">
                <div
                  className={
                    progressPercent === null
                      ? "update-progress-fill is-indeterminate"
                      : "update-progress-fill"
                  }
                  style={
                    progressPercent === null
                      ? undefined
                      : { width: `${progressPercent}%` }
                  }
                />
              </div>
              <div className="update-dialog-hint">
                {progressPercent !== null ? `${progressPercent}% · ` : ""}
                {formatBytes(dialogState.downloaded)}
                {dialogState.contentLength
                  ? ` / ${formatBytes(dialogState.contentLength)}`
                  : ""}
              </div>
              <div className="update-dialog-hint">
                下载完成后会自动覆盖安装并重新启动，请保持应用打开。
              </div>
            </div>
          ) : null}

          {dialogState.stage === "installing" ? (
            <div>
              <div className="update-dialog-title">
                正在安装 v{dialogState.version}
              </div>
              <div className="update-dialog-hint">
                安装完成后应用会自动重新启动，Windows 上可能会弹出安装程序窗口。
              </div>
            </div>
          ) : null}

          {dialogState.stage === "error" ? (
            <div>
              <div className="update-dialog-title update-dialog-title-error">
                检查更新失败
              </div>
              <div className="update-dialog-hint">
                请检查网络连接后重试；若问题持续，可从 {MANUAL_DOWNLOAD_URL} 手动下载安装包。
              </div>
              {dialogState.message ? (
                <pre className="update-dialog-error">{dialogState.message}</pre>
              ) : null}
            </div>
          ) : null}
        </div>

        {dialogState.stage === "available" ? (
          <div className="update-dialog-actions">
            <button
              type="button"
              className="secondary-button"
              onClick={closeDialog}
            >
              稍后
            </button>
            <button
              type="button"
              className="primary-button"
              onClick={() =>
                void startInstall(
                  dialogState.version,
                  dialogState.isSameVersionRebuild,
                )
              }
            >
              立即更新
            </button>
          </div>
        ) : null}

        {dialogState.stage === "up-to-date" ? (
          <div className="update-dialog-actions">
            {dialogState.latestInfo?.version ? (
              <button
                type="button"
                className="secondary-button"
                onClick={() =>
                  void startInstall(
                    dialogState.latestInfo?.version ||
                      dialogState.appInfo.version,
                    true,
                  )
                }
              >
                强制覆盖重装
              </button>
            ) : null}
            <button
              type="button"
              className="primary-button"
              onClick={closeDialog}
            >
              关闭
            </button>
          </div>
        ) : null}

        {dialogState.stage === "error" ? (
          <div className="update-dialog-actions">
            <button
              type="button"
              className="primary-button"
              onClick={closeDialog}
            >
              关闭
            </button>
          </div>
        ) : null}
      </div>
    </div>,
    document.body,
  );
}
