export type DesktopUpdateStatus =
  | { status: "unsupported" }
  | { status: "up-to-date" }
  | {
      status: "available";
      version: string;
      currentVersion: string;
      body?: string;
      pubDate?: string;
      isSameVersionRebuild?: boolean;
    };

export type DesktopAppInfo = {
  version: string;
  buildTimeUnix: number;
  pubDate?: string;
};

export type DesktopLatestManifestInfo = {
  version?: string;
  pubDate?: string;
  notes?: string;
};

export type DesktopUpdateProgress = {
  stage: "downloading" | "installing";
  downloaded: number;
  contentLength: number | null;
};

const NO_CACHE_HEADERS = { "Cache-Control": "no-cache" };
const PROGRESS_INTERVAL_MS = 150;

type TauriInternals = {
  invoke?: unknown;
};

export function isTauriDesktop(): boolean {
  const runtime = globalThis as { __TAURI_INTERNALS__?: TauriInternals };
  return Boolean(runtime.__TAURI_INTERNALS__?.invoke);
}

function normalizeVersion(version?: string): string {
  return (version || "").trim().replace(/^v/i, "");
}

function parsePubDateMs(pubDate?: string): number | null {
  if (!pubDate) {
    return null;
  }

  const timestamp = Date.parse(pubDate);
  return Number.isNaN(timestamp) ? null : timestamp;
}

function getLocalBuildTimestampMs(appInfo: DesktopAppInfo): number | null {
  const pubDateMs = parsePubDateMs(appInfo.pubDate);
  if (pubDateMs !== null) {
    return pubDateMs;
  }

  return appInfo.buildTimeUnix > 0 ? appInfo.buildTimeUnix * 1000 : null;
}

/**
 * Returns true when the remote manifest matches the current SemVer version
 * and carries a strictly newer build timestamp (pub_date).
 */
export function hasSameVersionNewerBuild(
  appInfo: DesktopAppInfo,
  latestInfo: DesktopLatestManifestInfo,
): boolean {
  const localVersion = normalizeVersion(appInfo.version);
  const remoteVersion = normalizeVersion(latestInfo.version);
  if (!localVersion || !remoteVersion || localVersion !== remoteVersion) {
    return false;
  }

  const remoteMs = parsePubDateMs(latestInfo.pubDate);
  const localMs = getLocalBuildTimestampMs(appInfo);
  if (remoteMs === null || localMs === null) {
    return false;
  }

  // Use strict greater-than so newer local builds or dev runs never loop.
  return remoteMs > localMs;
}

export async function getDesktopAppInfo(): Promise<DesktopAppInfo> {
  if (!isTauriDesktop()) {
    return { version: "", buildTimeUnix: 0 };
  }

  const { invoke } = await import("@tauri-apps/api/core");
  const { getVersion } = await import("@tauri-apps/api/app");
  const [version, buildInfo] = await Promise.all([
    getVersion(),
    invoke<{ build_time_unix?: number; pub_date?: string }>(
      "get_desktop_build_info",
    ),
  ]);

  return {
    version,
    buildTimeUnix: buildInfo.build_time_unix || 0,
    pubDate: buildInfo.pub_date,
  };
}

export async function getDesktopLatestManifestInfo(): Promise<DesktopLatestManifestInfo> {
  if (!isTauriDesktop()) {
    return {};
  }

  const { invoke } = await import("@tauri-apps/api/core");
  const manifestInfo = await invoke<{
    version?: string;
    pub_date?: string;
    notes?: string;
  }>("get_desktop_latest_manifest_info");

  return {
    version: manifestInfo.version,
    pubDate: manifestInfo.pub_date,
    notes: manifestInfo.notes,
  };
}

export async function setAvailableDesktopUpdate(
  version: string | null,
): Promise<void> {
  if (!isTauriDesktop()) {
    return;
  }

  const { invoke } = await import("@tauri-apps/api/core");
  await invoke("set_available_desktop_update", { version });
}

export async function checkDesktopUpdate(): Promise<DesktopUpdateStatus> {
  if (!isTauriDesktop()) {
    return { status: "unsupported" };
  }

  const { check } = await import("@tauri-apps/plugin-updater");
  const update = await check({ headers: NO_CACHE_HEADERS });

  if (update) {
    const result: DesktopUpdateStatus = {
      status: "available",
      version: update.version,
      currentVersion: update.currentVersion,
      body: update.body,
      pubDate: update.date,
      isSameVersionRebuild: false,
    };
    // Release the native update resource after reading metadata.
    await update.close();
    return result;
  }

  // Fall back to manifest pub_date comparison to detect same-version rebuilds.
  const [appInfo, latestInfo] = await Promise.all([
    getDesktopAppInfo(),
    getDesktopLatestManifestInfo(),
  ]);

  if (hasSameVersionNewerBuild(appInfo, latestInfo)) {
    return {
      status: "available",
      version: latestInfo.version || appInfo.version,
      currentVersion: appInfo.version,
      body: latestInfo.notes,
      pubDate: latestInfo.pubDate,
      isSameVersionRebuild: true,
    };
  }

  return { status: "up-to-date" };
}

export async function installDesktopUpdateAndRestart(
  onProgress?: (progress: DesktopUpdateProgress) => void,
): Promise<void> {
  if (!isTauriDesktop()) {
    throw new Error(
      "Desktop updater is only available in Tauri desktop builds.",
    );
  }

  const { check } = await import("@tauri-apps/plugin-updater");
  const { relaunch } = await import("@tauri-apps/plugin-process");
  const update = await check({ headers: NO_CACHE_HEADERS });

  if (!update) {
    return;
  }

  let downloaded = 0;
  let contentLength: number | null = null;
  let lastEmit = 0;

  try {
    await update.downloadAndInstall(
      (event) => {
        if (!onProgress) {
          return;
        }
        if (event.event === "Started") {
          contentLength = event.data.contentLength ?? null;
          lastEmit = Date.now();
          onProgress({ stage: "downloading", downloaded: 0, contentLength });
        } else if (event.event === "Progress") {
          downloaded += event.data.chunkLength;
          const now = Date.now();
          if (now - lastEmit < PROGRESS_INTERVAL_MS) {
            return;
          }
          lastEmit = now;
          onProgress({ stage: "downloading", downloaded, contentLength });
        } else if (event.event === "Finished") {
          onProgress({ stage: "installing", downloaded, contentLength });
        }
      },
      { headers: NO_CACHE_HEADERS },
    );
  } finally {
    await update.close().catch(() => undefined);
  }

  await relaunch();
}

export async function reinstallDesktopUpdateAndRestart(
  onProgress?: (progress: DesktopUpdateProgress) => void,
): Promise<void> {
  if (!isTauriDesktop()) {
    throw new Error(
      "Desktop updater is only available in Tauri desktop builds.",
    );
  }

  const { invoke } = await import("@tauri-apps/api/core");
  const { listen } = await import("@tauri-apps/api/event");
  const { relaunch } = await import("@tauri-apps/plugin-process");

  const unlisten = onProgress
    ? await listen<DesktopUpdateProgress>("desktop-update-progress", (event) => {
        onProgress(event.payload);
      })
    : undefined;

  try {
    await invoke("force_desktop_reinstall");
  } finally {
    unlisten?.();
  }

  await relaunch();
}
