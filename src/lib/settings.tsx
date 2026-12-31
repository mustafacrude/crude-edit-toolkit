import { createContext, useCallback, useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { createSaver } from "@/lib/settings-saver";
import { getSettings, isTauri, setSettings, type Settings } from "@/lib/tauri";

const DEFAULTS: Settings = {
  mode: "simple",
  downloadConcurrency: 3,
  downloadDir: "",
  namingTemplate: "{uploader}_{upload_date}_{title}",
  signIn: "none",
  browser: "firefox",
  cookiesFile: null,
  encoder: "auto",
  cpuLimit: 100,
  speedLimitMb: 0,
  firstRunDone: true, // a plain browser has no tools to set up
  notifyWhenDone: true,
  checkForUpdates: true,
  driveDir: "",
  driveParallel: 8,
};

interface SettingsState {
  settings: Settings;
  /** Saves a change. Resolves to an error message if Rust rejected it (and it was undone). */
  update: (patch: Partial<Settings>) => Promise<string | null>;
}

const SettingsContext = createContext<SettingsState | null>(null);

/** Settings live in Rust (settings.json); this mirrors them and saves changes back. */
export function SettingsProvider({ children }: { children: ReactNode }) {
  const [settings, setLocal] = useState<Settings | null>(isTauri() ? null : DEFAULTS);
  const current = useRef(settings);
  current.current = settings;

  useEffect(() => {
    if (!isTauri()) return;
    getSettings()
      .then(setLocal)
      .catch(() => setLocal(DEFAULTS));
  }, []);

  // Changes show at once, so toggles feel instant.
  const [save] = useState(() =>
    createSaver<Settings>(setLocal, async (next) => (isTauri() ? setSettings(next) : next)),
  );
  const update = useCallback(
    (patch: Partial<Settings>) => save(() => current.current ?? DEFAULTS, patch),
    [save],
  );

  // Wait for the saved mode so Pro users don't see Simple flash first.
  if (!settings) return null;
  return <SettingsContext.Provider value={{ settings, update }}>{children}</SettingsContext.Provider>;
}

export function useSettings() {
  const ctx = useContext(SettingsContext);
  if (!ctx) throw new Error("useSettings must be used inside SettingsProvider");
  return ctx;
}
