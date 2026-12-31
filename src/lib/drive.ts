// Google Drive folders: the typed bridge to src-tauri/src/drive, and the small decisions
// its screens share.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** The queue's name for a Drive folder download. */
export const DRIVE_MODULE = "drive-folder";

/** Files to fetch at once. */
export const PARALLEL = [4, 8, 16] as const;

/** What this computer is set up for. Never the keys themselves. */
export interface DriveAccount {
  /** Private folders can be signed in to. */
  client: boolean;
  /** Public folders work without signing in. */
  robot: boolean;
  signedIn: boolean;
}

/** One item and what there is to say about it. */
export interface DriveNote {
  path: string;
  why: string;
}

export interface NameChange {
  /** Its name in Drive. */
  from: string;
  /** Its place here. */
  to: string;
  why: "duplicate" | "notAllowed";
}

/** A folder that was read, compared with what's on this computer. */
export interface DrivePreview {
  scan: string;
  name: string;
  dir: string;
  public: boolean;
  files: number;
  bytes: number;
  /** Still to download, without the files that differ. */
  missing: number;
  missingBytes: number;
  done: number;
  differs: number;
  differsBytes: number;
  differing: string[];
  skipped: number;
  skips: DriveNote[];
  renamed: number;
  renames: NameChange[];
  /** Bytes that can be used where it will be saved, or null if that's unknown. */
  room: number | null;
}

export type RefusalKind = "needsSetup" | "needsSignIn" | "noAccess" | "stopped" | "other";

/** Why a folder couldn't be read. */
export interface Refusal {
  kind: RefusalKind;
  message: string;
}

/** A download as it goes, and how it ended. */
export interface DriveView {
  job: string;
  phase: "checking" | "downloading" | "finished" | "cancelled" | "stopped";
  name: string;
  dir: string;
  files: number;
  downloaded: number;
  bytes: number;
  doneBytes: number;
  /** Bytes per second. */
  speed: number;
  etaSecs: number | null;
  /** Nothing has arrived for a while. */
  waiting: boolean;
  active: { path: string; bytes: number; size: number }[];
  /** Here already before it started. */
  already: number;
  skipped: number;
  skips: DriveNote[];
  failed: number;
  failures: DriveNote[];
  error: string | null;
  needsSignIn: boolean;
}

export const driveAccount = () => invoke<DriveAccount>("drive_account");
/** Null when no file was picked. */
export const driveImportSetup = () => invoke<DriveAccount | null>("drive_import_setup");
export const driveSetClient = (id: string, secret: string) =>
  invoke<DriveAccount>("drive_set_client", { id, secret });
/** Where the setup file was saved, or null when no place was picked. */
export const driveExportSetup = () => invoke<string | null>("drive_export_setup");
export const driveSignIn = () => invoke<DriveAccount>("drive_sign_in");
export const driveCancelSignIn = () => invoke<void>("drive_cancel_sign_in");
export const driveSignOut = () => invoke<DriveAccount>("drive_sign_out");
export const driveScan = (link: string, dest: string, again: boolean) =>
  invoke<DrivePreview>("drive_scan", { link, dest, again });
export const driveStopScan = () => invoke<void>("drive_stop_scan");
export const driveStart = (scan: string, replace: boolean, parallel: number) =>
  invoke<string>("drive_start", { scan, replace, parallel });
export const driveView = (job: string) => invoke<DriveView | null>("drive_view", { job });

export const onDriveScanning = (handler: (found: number) => void): Promise<UnlistenFn> =>
  listen<number>("drive-scanning", (e) => handler(e.payload));
export const onDriveUpdated = (handler: (view: DriveView) => void): Promise<UnlistenFn> =>
  listen<DriveView>("drive-updated", (e) => handler(e.payload));

/** Whether a link is Google Drive's, so it goes to the Drive screen. */
export function isDriveLink(link: string): boolean {
  try {
    return new URL(link.trim()).hostname === "drive.google.com";
  } catch {
    return false;
  }
}

/** Whatever a failed scan threw, as something to show. */
export function asRefusal(e: unknown): Refusal {
  if (typeof e === "object" && e !== null && "kind" in e && "message" in e) return e as Refusal;
  return { kind: "other", message: String(e) };
}

export const count = (n: number, noun: string) => `${n.toLocaleString("en")} ${noun}${n === 1 ? "" : "s"}`;

/** What pressing Download would fetch, and whether there's room for it. */
export function toFetch(preview: DrivePreview, replace: boolean) {
  const files = preview.missing + (replace ? preview.differs : 0);
  const bytes = preview.missingBytes + (replace ? preview.differsBytes : 0);
  return { files, bytes, fits: preview.room == null || bytes <= preview.room };
}

/** How a finished download is summed up, and what to offer next. */
export function driveEnding(
  status: "done" | "failed" | "cancelled" | "interrupted",
  view: Pick<DriveView, "phase" | "failed" | "downloaded" | "files"> | null,
): { heading: string; tone: "ok" | "error" | "quiet"; again: "Resume" | "Retry failed" | null } {
  if (status === "cancelled") return { heading: "Cancelled", tone: "quiet", again: "Resume" };
  if (status === "done")
    return {
      heading: view?.files === 0 ? "Everything was already here" : "Done",
      tone: "ok",
      again: null,
    };
  if (view?.phase === "finished" && view.failed > 0)
    return {
      heading: `${count(view.failed, "file")} couldn't be downloaded`,
      tone: "error",
      again: "Retry failed",
    };
  return { heading: "The download stopped", tone: "error", again: "Resume" };
}
