import {
  createContext,
  useContext,
  useEffect,
  useState,
  type ReactNode,
} from "react";
export { hasUpdate, withoutUntrunc, withoutYtDlp } from "@/lib/update-status";
import { isTauri, onUpdatesFound, type UpdatesFound } from "@/lib/tauri";

interface UpdatesState {
  /** What the last look for updates found, or null if nothing newer (or not looked yet). */
  found: UpdatesFound | null;
  setFound: (found: UpdatesFound | null) => void;
}

const UpdatesContext = createContext<UpdatesState | null>(null);

/** Holds what the check at launch (or the Check button) found, for the top bar and Settings. */
export function UpdatesProvider({ children }: { children: ReactNode }) {
  const [found, setFound] = useState<UpdatesFound | null>(null);

  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    let cancelled = false;
    void onUpdatesFound(setFound).then((unlisten) =>
      cancelled ? unlisten() : (stop = unlisten),
    );
    return () => {
      cancelled = true;
      stop?.();
    };
  }, []);

  return (
    <UpdatesContext.Provider value={{ found, setFound }}>
      {children}
    </UpdatesContext.Provider>
  );
}

export function useUpdates() {
  const ctx = useContext(UpdatesContext);
  if (!ctx) throw new Error("useUpdates must be used inside UpdatesProvider");
  return ctx;
}
