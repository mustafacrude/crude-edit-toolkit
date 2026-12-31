import { FileKey2, LoaderCircle, LogIn } from "lucide-react";
import { useState } from "react";
import {
  driveCancelSignIn,
  driveImportSetup,
  driveSetClient,
  driveSignIn,
  type DriveAccount,
} from "@/lib/drive";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

/** Adds a setup file, or a client ID and secret typed in by hand. */
export function DriveSetup({
  onChange,
  again = false,
}: {
  onChange: (account: DriveAccount) => void;
  /** There's a setup already: this replaces it. */
  again?: boolean;
}) {
  const [typing, setTyping] = useState(false);
  const [id, setId] = useState("");
  const [secret, setSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const run = async (work: () => Promise<DriveAccount | null>) => {
    setBusy(true);
    setError(null);
    try {
      const account = await work();
      if (account) {
        setTyping(false);
        setId("");
        setSecret("");
        onChange(account);
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap gap-2">
        <Button
          size="sm"
          variant={again ? "outline" : "default"}
          disabled={busy}
          onClick={() => void run(driveImportSetup)}
        >
          <FileKey2 />
          {again ? "Import another setup file" : "Import a setup file"}
        </Button>
        <Button
          size="sm"
          variant="ghost"
          aria-expanded={typing}
          onClick={() => setTyping((t) => !t)}
        >
          Type in a client ID
        </Button>
      </div>
      {typing && (
        <form
          className="flex max-w-[520px] flex-col gap-2.5"
          onSubmit={(e) => {
            e.preventDefault();
            void run(() => driveSetClient(id, secret));
          }}
        >
          <div className="flex flex-col gap-1.5">
            <Label htmlFor="drive-client-id" className="text-xs text-muted-foreground">
              Client ID
            </Label>
            <Input
              id="drive-client-id"
              value={id}
              autoComplete="off"
              spellCheck={false}
              placeholder="…apps.googleusercontent.com"
              className="font-mono text-[13px]"
              onChange={(e) => setId(e.target.value)}
            />
          </div>
          <div className="flex flex-col gap-1.5">
            <Label htmlFor="drive-client-secret" className="text-xs text-muted-foreground">
              Client secret
            </Label>
            <Input
              id="drive-client-secret"
              type="password"
              value={secret}
              autoComplete="off"
              className="font-mono text-[13px]"
              onChange={(e) => setSecret(e.target.value)}
            />
          </div>
          <Button
            type="submit"
            size="sm"
            className="self-start"
            disabled={busy || !id.trim() || !secret.trim()}
          >
            Save
          </Button>
        </form>
      )}
      {error && <p className="text-[13px] text-status-error">{error}</p>}
    </div>
  );
}

/** Opens Google's sign-in in the browser and waits there with a way out. */
export function DriveSignIn({
  label = "Sign in with Google",
  onChange,
}: {
  label?: string;
  onChange: (account: DriveAccount) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const signIn = async () => {
    setBusy(true);
    setError(null);
    try {
      onChange(await driveSignIn());
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" disabled={busy} onClick={() => void signIn()}>
          {busy ? (
            <LoaderCircle className="animate-spin motion-reduce:animate-none" />
          ) : (
            <LogIn />
          )}
          {busy ? "Waiting for your browser…" : label}
        </Button>
        {busy && (
          <Button size="sm" variant="ghost" onClick={() => void driveCancelSignIn()}>
            Cancel
          </Button>
        )}
      </div>
      {busy && (
        <p className="text-xs text-muted-foreground">
          Finish signing in on the page that just opened, then come back here.
        </p>
      )}
      {error && <p className="text-[13px] text-status-error">{error}</p>}
    </div>
  );
}
