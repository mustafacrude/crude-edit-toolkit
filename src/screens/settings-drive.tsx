import { useEffect, useState } from "react";
import { useAppNav } from "@/lib/app-nav";
import {
  driveAccount,
  driveExportSetup,
  driveSignOut,
  type DriveAccount,
} from "@/lib/drive";
import { isTauri } from "@/lib/tauri";
import { DriveSetup, DriveSignIn } from "@/components/drive-account";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";

const NONE: DriveAccount = { client: false, robot: false, signedIn: false };

/** One thing the setup covers, and whether it's ready. */
function Line({
  title,
  body,
  state,
  ok,
  children,
}: {
  title: string;
  body: string;
  state: string;
  ok: boolean;
  children?: React.ReactNode;
}) {
  return (
    <li className="flex flex-col gap-2 py-3">
      <div className="flex items-center gap-3">
        <div className="flex min-w-0 flex-1 flex-col">
          <span className="text-[13px] font-medium">{title}</span>
          <span className="text-xs text-muted-foreground">{body}</span>
        </div>
        <Badge
          variant="outline"
          className={ok ? "border-status-ok/40 text-status-ok" : "text-muted-foreground"}
        >
          {state}
        </Badge>
      </div>
      {children}
    </li>
  );
}

export function DriveSettings() {
  const { navigate } = useAppNav();
  const [account, setAccount] = useState<DriveAccount | null>(null);
  const [saved, setSaved] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!isTauri()) return setAccount(NONE);
    driveAccount().then(setAccount, (e) => {
      setAccount(NONE);
      setError(String(e));
    });
  }, []);

  const changed = (next: DriveAccount) => {
    setAccount(next);
    setSaved(null);
    setError(null);
  };
  const act = (work: () => Promise<void>) => () => {
    setError(null);
    work().catch((e) => setError(String(e)));
  };

  const { client, robot, signedIn } = account ?? NONE;
  const ready = client || robot;

  return (
    <Card id="settings-drive" className="scroll-mt-4">
      <CardHeader>
        <CardTitle>Google Drive</CardTitle>
        <CardDescription>
          Downloads shared Drive folders. It can only read: nothing in Drive is ever changed.
        </CardDescription>
      </CardHeader>
      <CardContent className="flex flex-col gap-3">
        {account && !ready && (
          <p className="max-w-[62ch] text-[13px] text-muted-foreground">
            Not set up yet. If someone on your team sent you a Drive setup file, import it. To make
            your own,{" "}
            <button
              type="button"
              onClick={() => navigate("help")}
              className="rounded-sm text-foreground underline underline-offset-3 outline-none focus-visible:ring-3 focus-visible:ring-ring/50"
            >
              follow section 15 of the Handbook
            </button>
            .
          </p>
        )}
        {ready && (
          <ul className="-my-1 divide-y">
            <Line
              title="Public folders"
              body={
                robot
                  ? "Anything shared with “Anyone with the link” downloads without signing in."
                  : "This setup has no service account, so public folders need a sign-in too."
              }
              state={robot ? "Ready" : "Needs sign-in"}
              ok={robot}
            />
            <Line
              title="Private folders"
              body={
                !client
                  ? "This setup has no client ID, so private folders can't be opened."
                  : signedIn
                    ? "You're signed in. Folders shared with your Google account can be downloaded."
                    : "Sign in with the Google account the folders are shared with."
              }
              state={!client ? "Not included" : signedIn ? "Signed in" : "Signed out"}
              ok={signedIn}
            >
              {client && !signedIn && <DriveSignIn onChange={changed} />}
              {signedIn && (
                <Button
                  size="sm"
                  variant="outline"
                  className="self-start"
                  onClick={act(async () => changed(await driveSignOut()))}
                >
                  Sign out
                </Button>
              )}
            </Line>
          </ul>
        )}
        {account && <DriveSetup onChange={changed} again={ready} />}
        {ready && (
          <div className="flex flex-col gap-1.5 border-t pt-3">
            <Button
              size="sm"
              variant="outline"
              className="self-start"
              onClick={act(async () => setSaved(await driveExportSetup()))}
            >
              Save the setup file for teammates
            </Button>
            <p className="max-w-[62ch] text-xs text-muted-foreground">
              Treat the file like a password and send it only to your team. It never includes your
              sign-in: everyone uses their own Google account.
            </p>
            {saved && (
              <p className="truncate text-xs text-status-ok selectable" title={saved}>
                Saved to {saved}
              </p>
            )}
          </div>
        )}
        {error && <p className="text-[13px] text-status-error">{error}</p>}
      </CardContent>
    </Card>
  );
}
