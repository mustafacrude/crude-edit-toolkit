import type { UpdatesFound } from "./tauri.ts";

/** True when there's anything to install. */
export const hasUpdate = (found: UpdatesFound | null) =>
  !!found &&
  (!!found.app || !!found.ytDlp?.available || !!found.untrunc?.available);

const ifAny = (found: UpdatesFound | null) =>
  hasUpdate(found) ? found : null;

/** What's left to install once untrunc has been updated; null when nothing is. */
export const withoutUntrunc = (found: UpdatesFound | null) =>
  ifAny(found && { ...found, untrunc: null });

/** The same for yt-dlp. */
export const withoutYtDlp = (found: UpdatesFound | null) =>
  ifAny(found && { ...found, ytDlp: null });
