import {
  Check,
  ChevronRight,
  Copy,
  Download as DownloadIcon,
  FolderOpen,
  LoaderCircle,
  RotateCcw,
  TriangleAlert,
  X,
} from "lucide-react";
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { useAppNav } from "@/lib/app-nav";
import {
  asRefusal,
  count,
  driveEnding,
  driveScan,
  driveStart,
  driveStopScan,
  driveView,
  onDriveScanning,
  onDriveUpdated,
  PARALLEL,
  toFetch,
  type DriveNote,
  type DrivePreview,
  type DriveView,
  type NameChange,
  type Refusal,
} from "@/lib/drive";
import { bytes, clock } from "@/lib/format";
import { ACTIVE, useJobs } from "@/lib/jobs";
import { PAGE_FRAME } from "@/lib/page";
import { isLink } from "@/lib/pasted";
import { useSettings } from "@/lib/settings";
import {
  cancelJob,
  jobLog,
  openJobOutput,
  pickFolder,
  retryJob,
  type Job,
  type Mode,
} from "@/lib/tauri";
import { cn } from "@/lib/utils";
import { DriveSetup, DriveSignIn } from "@/components/drive-account";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { FlowFrame, OptionCards } from "@/screens/simple/flow";

/** A Google Drive folder: what's in it, then its download. The same in both modes. */
export function DriveScreen({ mode }: { mode: Mode }) {
  const { driveJob, downloadUrl } = useAppNav();
  const frame = (step: number, title: string, intro: string, children: ReactNode) =>
    mode === "simple" ? (
      <FlowFrame title={title} intro={intro} step={step} steps={3}>
        {children}
      </FlowFrame>
    ) : (
      <div className={cn(PAGE_FRAME, "gap-4")}>
        <div className="flex flex-col gap-1">
          <h1 className="text-xl font-semibold tracking-[-0.015em]">{title}</h1>
          <p className="text-[13px] text-muted-foreground">{intro}</p>
        </div>
        {children}
      </div>
    );
  return driveJob
    ? frame(
        3,
        "Your Drive download",
        "Files land in the folder as they finish. You can keep using other apps.",
        <DriveJob id={driveJob} link={downloadUrl} />,
      )
    : frame(
        2,
        "Download a Drive folder",
        "Everything in it, with the same names and folders as in Drive.",
        <DriveCheck />,
      );
}

type Reading =
  | { state: "reading"; found: number }
  | { state: "ready"; preview: DrivePreview }
  | { state: "refused"; refusal: Refusal };

/** Counts scans, so a slow answer to an earlier one is never shown. */
let turn = 0;

function DriveCheck() {
  const { downloadUrl, openDownload, openDriveJob } = useAppNav();
  const { settings, update } = useSettings();
  const [link, setLink] = useState(downloadUrl);
  const [reading, setReading] = useState<Reading>({ state: "reading", found: 0 });
  const [replace, setReplace] = useState(false);
  const [advanced, setAdvanced] = useState(false);
  const [starting, setStarting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const dest = settings.driveDir || settings.downloadDir;

  const scan = useCallback(
    async (again: boolean) => {
      const mine = ++turn;
      setReading({ state: "reading", found: 0 });
      setError(null);
      try {
        const preview = await driveScan(downloadUrl, dest, again);
        if (mine === turn) setReading({ state: "ready", preview });
      } catch (e) {
        if (mine === turn) setReading({ state: "refused", refusal: asRefusal(e) });
      }
    },
    [downloadUrl, dest],
  );

  // Reads the folder at once, and compares again when another destination is picked.
  useEffect(() => {
    void scan(false);
    return () => {
      const left = turn;
      // Another scan may already have taken over; only stop one that nobody waits for.
      setTimeout(() => left === turn && void driveStopScan().catch(() => {}), 0);
    };
  }, [scan]);

  useEffect(() => {
    let stop: (() => void) | undefined;
    let gone = false;
    void onDriveScanning((found) =>
      setReading((r) => (r.state === "reading" ? { state: "reading", found } : r)),
    ).then((u) => (gone ? u() : (stop = u)));
    return () => {
      gone = true;
      stop?.();
    };
  }, []);

  const chooseFolder = async () => {
    const dir = await pickFolder().catch(() => null);
    if (dir) setError(await update({ driveDir: dir }));
  };

  const start = async (preview: DrivePreview) => {
    setStarting(true);
    setError(null);
    try {
      openDriveJob(
        await driveStart(preview.scan, replace, settings.driveParallel),
        downloadUrl,
      );
    } catch (e) {
      setError(String(e));
      setStarting(false);
    }
  };

  const preview = reading.state === "ready" ? reading.preview : null;
  const plan = preview && toFetch(preview, replace && preview.differs > 0);

  return (
    <>
      <form
        className="flex gap-2 rounded-[14px] border border-input bg-card p-1.5"
        onSubmit={(e) => {
          e.preventDefault();
          if (link.trim() === downloadUrl.trim()) void scan(true);
          else openDownload(link.trim());
        }}
      >
        <Input
          value={link}
          aria-label="Link"
          placeholder="Paste a Google Drive folder link"
          className="h-10 border-0 bg-transparent font-mono text-[13px] shadow-none focus-visible:ring-0 dark:bg-transparent"
          onChange={(e) => {
            setLink(e.target.value);
            if (
              isLink(e.target.value) &&
              e.nativeEvent instanceof InputEvent &&
              e.nativeEvent.inputType === "insertFromPaste"
            )
              openDownload(e.target.value.trim());
          }}
        />
        <Button
          type="submit"
          variant="outline"
          className="h-10 rounded-[10px] px-4"
          disabled={!isLink(link) || reading.state === "reading"}
        >
          {link.trim() === downloadUrl.trim() ? "Check again" : "Check link"}
        </Button>
      </form>

      <div className="flex items-center gap-3 rounded-[14px] border bg-card px-4 py-3">
        <div className="flex min-w-0 flex-1 flex-col gap-0.5">
          <span className="text-xs text-muted-foreground">Save to</span>
          <span className="font-mono text-xs break-all selectable">
            {preview?.dir ?? dest}
          </span>
        </div>
        {preview?.room != null && (
          <span className="shrink-0 text-xs text-faint tabular-nums">
            {bytes(preview.room)} free
          </span>
        )}
        <Button variant="outline" size="sm" onClick={() => void chooseFolder()}>
          <FolderOpen />
          Change
        </Button>
      </div>

      {reading.state === "reading" && (
        <Panel>
          <div className="flex items-center gap-3">
            <LoaderCircle
              className="size-4 animate-spin text-muted-foreground motion-reduce:animate-none"
              aria-hidden
            />
            <span className="flex-1 text-[13px] text-muted-foreground tabular-nums">
              {reading.found > 0
                ? `Reading the folder… ${count(reading.found, "item")} so far`
                : "Reading the folder…"}
            </span>
            <Button variant="ghost" size="sm" onClick={() => void driveStopScan()}>
              Stop
            </Button>
          </div>
        </Panel>
      )}

      {reading.state === "refused" && (
        <Refused refusal={reading.refusal} onAgain={() => void scan(true)} />
      )}

      {preview && plan && (
        <Panel>
          <div className="flex items-start gap-3.5">
            <span className="grid size-10 shrink-0 place-items-center rounded-[10px] bg-primary-soft">
              <FolderOpen className="size-5 text-primary-ink" aria-hidden />
            </span>
            <div className="flex min-w-0 flex-col gap-0.5">
              <span className="text-[15px] font-semibold break-words selectable">
                {preview.name}
              </span>
              <span className="text-[13px] text-muted-foreground tabular-nums">
                {count(preview.files, "file")} · {bytes(preview.bytes)}
                {preview.done > 0 &&
                  ` · ${count(preview.done, "file")} already here`}
              </span>
            </div>
          </div>

          {preview.differs > 0 && (
            <div className="flex flex-col gap-2.5 rounded-[12px] border border-status-warn/30 bg-status-warn/[0.05] p-3.5">
              <p className="text-[13px]">
                {preview.differs === 1
                  ? "1 file in this folder on your computer isn't the same as the one in Drive. It may be an older version, one you changed, or from another Drive folder with the same name."
                  : `${count(preview.differs, "file")} in this folder on your computer aren't the same as the ones in Drive. They may be older versions, ones you changed, or from another Drive folder with the same name.`}
              </p>
              <OptionCards
                label="Which should be kept?"
                value={replace ? "drive" : "mine"}
                onChange={(v) => setReplace(v === "drive")}
                options={[
                  {
                    value: "mine",
                    title: preview.differs === 1 ? "Keep mine" : "Keep all of mine",
                    body: "Nothing on this computer is overwritten.",
                  },
                  {
                    value: "drive",
                    title: "Replace with Drive's",
                    body: `Downloads ${bytes(preview.differsBytes)} and overwrites ${preview.differs === 1 ? "your copy" : "your copies"} for good.`,
                  },
                ]}
              />
              <Details label="Show which" total={preview.differs}>
                {preview.differing.map((path) => (
                  <Row key={path} path={path} />
                ))}
              </Details>
            </div>
          )}
          <Notes
            label={(n) => `${count(n, "item")} can't be downloaded`}
            notes={preview.skips}
            total={preview.skipped}
          />
          <Renames renames={preview.renames} total={preview.renamed} />

          <div className="flex flex-col gap-3">
            <button
              type="button"
              aria-expanded={advanced}
              onClick={() => setAdvanced((a) => !a)}
              className="flex items-center gap-1 self-start rounded-md text-[13px] text-muted-foreground outline-none hover:text-foreground focus-visible:ring-3 focus-visible:ring-ring/50"
            >
              <ChevronRight className={cn("size-3.5", advanced && "rotate-90")} aria-hidden />
              Advanced
            </button>
            {advanced && (
              <div className="flex flex-wrap items-center gap-3">
                <span className="text-[13px]" id="drive-parallel">
                  Files at once
                </span>
                <ToggleGroup
                  type="single"
                  variant="outline"
                  size="sm"
                  spacing={0}
                  value={String(settings.driveParallel)}
                  onValueChange={(v) => v && void update({ driveParallel: Number(v) })}
                  aria-labelledby="drive-parallel"
                >
                  {PARALLEL.map((n) => (
                    <ToggleGroupItem key={n} value={String(n)}>
                      {n}
                    </ToggleGroupItem>
                  ))}
                </ToggleGroup>
                <span className="text-xs text-faint">
                  8 suits most. Try 16 on a very fast connection, 4 on a slow drive.
                </span>
              </div>
            )}
          </div>

          {!plan.fits && (
            <p className="text-[13px] text-status-error" role="alert">
              There isn't enough room here. This needs {bytes(plan.bytes)} and{" "}
              {bytes(preview.room ?? 0)} can be used. Free up some space or choose another folder.
            </p>
          )}
          <div className="flex flex-wrap items-center gap-3">
            {plan.files > 0 ? (
              <Button
                size="lg"
                disabled={!plan.fits || starting}
                onClick={() => void start(preview)}
              >
                <DownloadIcon />
                Download {count(plan.files, "file")} ({bytes(plan.bytes)})
              </Button>
            ) : (
              <p className="flex items-center gap-2 text-[13px]">
                <Check className="size-4 text-status-ok" aria-hidden />
                {preview.files === 0
                  ? "There are no files to download in this folder."
                  : preview.differs > 0
                    ? "Everything else is already here."
                    : "Everything that can be downloaded is already here."}
              </p>
            )}
          </div>
        </Panel>
      )}
      {error && <p className="text-[13px] text-status-error">{error}</p>}
    </>
  );
}

/** Why the folder couldn't be read, with the way past it. */
function Refused({ refusal, onAgain }: { refusal: Refusal; onAgain: () => void }) {
  const { navigate, openSettings } = useAppNav();
  const { kind, message } = refusal;
  if (kind === "needsSetup")
    return (
      <Panel>
        <div className="flex flex-col gap-1">
          <span className="text-[15px] font-semibold">Set up Google Drive first</span>
          <p className="max-w-[62ch] text-[13px] text-muted-foreground">
            You do this once. If someone on your team sent you a Drive setup file, import it here.
            To make your own,{" "}
            <button
              type="button"
              onClick={() => navigate("help")}
              className="rounded-sm text-foreground underline underline-offset-3 outline-none focus-visible:ring-3 focus-visible:ring-ring/50"
            >
              follow section 15 of the Handbook
            </button>
            .
          </p>
        </div>
        <DriveSetup onChange={onAgain} />
      </Panel>
    );
  if (kind === "needsSignIn")
    return (
      <Panel>
        <p className="text-[13px]">{message}</p>
        <DriveSignIn onChange={onAgain} />
      </Panel>
    );
  return (
    <div className="flex flex-col gap-3 rounded-[14px] border border-status-error/30 bg-status-error/[0.06] p-4">
      <p className="text-[13px] break-words text-status-error" role="alert">
        {kind === "stopped" ? "Stopped before the whole folder was read." : message}
      </p>
      <div className="flex flex-wrap items-start gap-2">
        <Button size="sm" variant="outline" onClick={onAgain}>
          <RotateCcw />
          Try again
        </Button>
        {kind === "noAccess" && message.includes("signed in") && (
          <DriveSignIn label="Use another Google account" onChange={onAgain} />
        )}
        {message.includes("setup file") && (
          <Button size="sm" variant="ghost" onClick={() => openSettings("drive")}>
            Open Drive settings
          </Button>
        )}
      </div>
    </div>
  );
}

/** The latest detail of a download, kept up to date while it runs. */
function useDriveView(id: string): DriveView | null {
  const [view, setView] = useState<DriveView | null>(null);
  useEffect(() => {
    let stop: (() => void) | undefined;
    let gone = false;
    let heard = false;
    void onDriveUpdated((next) => {
      if (next.job !== id || gone) return;
      heard = true;
      setView(next);
    }).then((u) => {
      if (gone) return u();
      stop = u;
      // Asked for after listening began, so nothing falls in between.
      driveView(id).then((v) => !heard && !gone && setView(v), () => {});
    });
    return () => {
      gone = true;
      stop?.();
    };
  }, [id]);
  return view;
}

function DriveJob({ id, link }: { id: string; link: string }) {
  const { jobs } = useJobs();
  const { openDownload } = useAppNav();
  const view = useDriveView(id);
  const [stopping, setStopping] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const job = jobs.find((j) => j.id === id);

  if (!job)
    return (
      <Panel>
        <p className="text-[13px] text-muted-foreground">
          This download isn't in the list any more. Check the folder again to pick up where it
          stopped.
        </p>
        <Button size="sm" className="self-start" onClick={() => openDownload(link)}>
          Check the folder
        </Button>
      </Panel>
    );
  if (!ACTIVE.has(job.status)) return <DriveEnd job={job} view={view} link={link} />;

  const share = view && view.bytes > 0 ? view.doneBytes / view.bytes : 0;
  const downloading = job.status === "running" && view?.phase === "downloading";
  const percent = Math.min(99, Math.floor(share * 100));
  return (
    <Panel>
      <div className="flex items-baseline justify-between gap-3">
        <span className="min-w-0 truncate text-[15px] font-semibold" title={job.title}>
          {job.title}
        </span>
        {downloading && (
          <span className="text-[22px] font-semibold tracking-[-0.02em] tabular-nums">
            {percent}%
          </span>
        )}
      </div>
      <Bar value={downloading ? share : null} label="Whole folder" />
      <p className="text-xs text-faint tabular-nums">
        {job.status === "queued"
          ? "Waiting for the Drive download ahead of it to finish."
          : !downloading || !view
            ? "Getting ready…"
            : [
                `${view.downloaded.toLocaleString("en")} of ${count(view.files, "file")}`,
                `${bytes(view.doneBytes)} of ${bytes(view.bytes)}`,
                view.speed > 0 && `${bytes(view.speed)}/s`,
                view.etaSecs != null && `${clock(view.etaSecs)} left`,
              ]
                .filter(Boolean)
                .join(" · ")}
      </p>
      {view?.waiting && (
        <p className="text-[13px] text-status-warn">
          Nothing has arrived for a while. Check your internet connection; it carries on by itself
          when that's back.
        </p>
      )}
      {downloading && view.active.length > 0 && (
        <ul className="flex flex-col gap-2.5 border-t pt-3" aria-label="Files downloading now">
          {view.active.map((file) => (
            <li key={file.path} className="flex flex-col gap-1">
              <div className="flex items-baseline justify-between gap-3 text-xs">
                <span className="min-w-0 truncate font-mono" title={file.path}>
                  {file.path}
                </span>
                <span className="shrink-0 text-faint tabular-nums">
                  {file.size > 0 && file.bytes >= file.size
                    ? "Checking it arrived intact…"
                    : `${bytes(file.bytes)} of ${bytes(file.size)}`}
                </span>
              </div>
              <Bar value={file.size > 0 ? file.bytes / file.size : 0} label={file.path} />
            </li>
          ))}
        </ul>
      )}
      {view && view.failed > 0 && (
        <p className="text-[13px] text-status-error">
          {count(view.failed, "file")} couldn't be downloaded so far. The rest carries on.
        </p>
      )}
      <div className="flex flex-wrap items-center gap-3">
        <Button
          size="sm"
          variant="outline"
          disabled={stopping}
          onClick={() => {
            setStopping(true);
            setError(null);
            cancelJob(id).catch((e) => {
              setError(String(e));
              setStopping(false);
            });
          }}
        >
          <X />
          {stopping ? "Cancelling…" : "Cancel"}
        </Button>
        <span className="text-xs text-faint">
          Files that finished are kept, and Resume gets the rest.
        </span>
      </div>
      {error && <p className="text-[13px] text-status-error">{error}</p>}
    </Panel>
  );
}

function DriveEnd({ job, view, link }: { job: Job; view: DriveView | null; link: string }) {
  const { openDownload, openDriveJob } = useAppNav();
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [signedIn, setSignedIn] = useState(false);
  const ending = driveEnding(job.status as Parameters<typeof driveEnding>[0], view);
  const Icon = ending.tone === "ok" ? Check : ending.tone === "error" ? TriangleAlert : X;
  const act = (work: () => Promise<unknown>) => () => {
    setError(null);
    work().catch((e) => setError(String(e)));
  };
  const again = act(async () => {
    const [id] = await retryJob(job.id);
    openDriveJob(id, link);
  });
  const signInFirst = view?.needsSignIn === true && !signedIn;

  return (
    <Panel>
      <div className="flex items-center gap-2.5">
        <span
          className={cn(
            "grid size-6 shrink-0 place-items-center rounded-full",
            ending.tone === "ok"
              ? "bg-status-ok/15 text-status-ok"
              : ending.tone === "error"
                ? "bg-status-error/15 text-status-error"
                : "bg-accent text-muted-foreground",
          )}
          aria-hidden
        >
          <Icon className="size-3.5" />
        </span>
        <h2 className="text-[15px] font-semibold">{ending.heading}</h2>
      </div>
      <p className="font-mono text-xs break-all text-muted-foreground selectable">
        {job.outputs[0]}
      </p>
      {view && (
        <dl className="grid grid-cols-[repeat(auto-fit,minmax(120px,1fr))] gap-2.5">
          <Stat label="Downloaded" value={view.downloaded} />
          <Stat label="Already here" value={view.already} />
          <Stat label="Skipped" value={view.skipped} />
          <Stat label="Failed" value={view.failed} bad />
        </dl>
      )}
      {(view?.error ?? (view ? null : job.error)) && (
        <p className="text-[13px] break-words text-status-error" role="alert">
          {view?.error ?? job.error}
        </p>
      )}
      {signInFirst && (
        <DriveSignIn
          onChange={() => {
            setSignedIn(true);
            again();
          }}
        />
      )}
      <div className="flex flex-wrap gap-2">
        {ending.again && !signInFirst && (
          <Button size="sm" onClick={again}>
            <RotateCcw />
            {ending.again}
          </Button>
        )}
        <Button
          size="sm"
          variant={ending.again || signInFirst ? "outline" : "default"}
          onClick={act(() => openJobOutput(job.id))}
        >
          <FolderOpen />
          Open folder
        </Button>
        <Button
          size="sm"
          variant="outline"
          onClick={act(async () => {
            await navigator.clipboard.writeText(await jobLog(job.id));
            setCopied(true);
            setTimeout(() => setCopied(false), 1500);
          })}
        >
          <Copy />
          {copied ? "Copied" : "Copy log"}
        </Button>
        <Button size="sm" variant="ghost" onClick={() => openDownload(link)}>
          Check the folder again
        </Button>
        <Button size="sm" variant="ghost" onClick={() => openDownload("")}>
          Download something else
        </Button>
      </div>
      {error && <p className="text-[13px] text-status-error">{error}</p>}
      {view && (
        <>
          <Notes
            label={(n) => `${count(n, "file")} failed`}
            notes={view.failures}
            total={view.failed}
            open
          />
          <Notes
            label={(n) => `${count(n, "item")} skipped`}
            notes={view.skips}
            total={view.skipped}
          />
        </>
      )}
    </Panel>
  );
}

function Panel({ children }: { children: ReactNode }) {
  return <div className="flex flex-col gap-4 rounded-2xl border bg-card p-5">{children}</div>;
}

function Stat({ label, value, bad = false }: { label: string; value: number; bad?: boolean }) {
  return (
    <div className="flex flex-col-reverse gap-0.5 rounded-[10px] border bg-background px-3 py-2">
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd
        className={cn(
          "text-[18px] font-semibold tabular-nums",
          bad && value > 0 && "text-status-error",
        )}
      >
        {value.toLocaleString("en")}
      </dd>
    </div>
  );
}

function Bar({ value, label }: { value: number | null; label: string }) {
  return (
    <div
      className="h-1.5 overflow-hidden rounded-full bg-accent"
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={value == null ? undefined : Math.floor(value * 100)}
    >
      <div
        className={cn(
          "h-full rounded-full bg-progress",
          value == null && "w-1/3 animate-pulse opacity-60 motion-reduce:animate-none",
        )}
        style={value == null ? undefined : { width: `${Math.max(1, value * 100)}%` }}
      />
    </div>
  );
}

/** A list folded behind its own summary. The backend sends the first 500 of a long one. */
function Details({
  label,
  total,
  open = false,
  children,
}: {
  label: string;
  total: number;
  open?: boolean;
  children: ReactNode[];
}) {
  return (
    <details open={open} className="group">
      <summary className="flex cursor-pointer list-none items-center gap-1 rounded-md text-[13px] text-muted-foreground outline-none hover:text-foreground focus-visible:ring-3 focus-visible:ring-ring/50">
        <ChevronRight className="size-3.5 group-open:rotate-90" aria-hidden />
        {label}
      </summary>
      <ul className="mt-2 flex max-h-56 flex-col gap-1.5 overflow-y-auto rounded-md border bg-background p-2.5">
        {children}
        {total > children.length && (
          <li className="text-xs text-faint">
            and {(total - children.length).toLocaleString("en")} more
          </li>
        )}
      </ul>
    </details>
  );
}

function Row({ path, why }: { path: string; why?: ReactNode }) {
  return (
    <li className="flex flex-col text-xs">
      <span className="font-mono break-all selectable">{path}</span>
      {why && <span className="text-faint">{why}</span>}
    </li>
  );
}

function Notes({
  label,
  notes,
  total,
  open,
}: {
  label: (n: number) => string;
  notes: DriveNote[];
  total: number;
  open?: boolean;
}) {
  if (total === 0) return null;
  return (
    <Details label={label(total)} total={total} open={open}>
      {notes.map((n) => (
        <Row key={n.path} path={n.path} why={n.why} />
      ))}
    </Details>
  );
}

function Renames({ renames, total }: { renames: NameChange[]; total: number }) {
  if (total === 0) return null;
  return (
    <Details
      label={`${count(total, "name")} ${total === 1 ? "is" : "are"} different here than in Drive`}
      total={total}
    >
      {renames.map((r) => (
        <Row
          key={r.to}
          path={r.to}
          why={
            <>
              “{r.from}” in Drive.{" "}
              {r.why === "duplicate"
                ? "Something else in that folder has the same name, so both are kept."
                : "This computer doesn't allow that name."}
            </>
          }
        />
      ))}
    </Details>
  );
}
