// A stand-in for Google on this computer, for testing Drive downloads with the real rclone and
// no Google account. It is an HTTPS proxy that answers for Google's own host names with a
// throwaway certificate, so rclone runs exactly as it does for real.
//
//   const google = await startFakeGoogle(dir);   // dir: a scratch folder for the certificate
//   spawn(rclone, ..., { env: { ...env, HTTPS_PROXY: google.proxy, RCLONE_CA_CERT: google.ca } })
//
// Hosts it doesn't know are refused, so a test can never reach the internet.

import { execFileSync } from "node:child_process";
import { createHash, generateKeyPairSync, randomBytes } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import net from "node:net";
import path from "node:path";

const HOSTS = ["www.googleapis.com", "oauth2.googleapis.com", "accounts.google.com"];
export const FOLDER = "application/vnd.google-apps.folder";
export const SHORTCUT = "application/vnd.google-apps.shortcut";
export const DOC = "application/vnd.google-apps.document";

/** Which sign-in a request came with. */
export const EDITOR = "editor-token";
export const ROBOT = "robot-token";

function certificate(dir) {
  const p = (name) => path.join(dir, name);
  writeFileSync(
    p("openssl.cnf"),
    `[req]
distinguished_name=dn
prompt=no
[dn]
CN=Fake Google (tests only)
[ca]
basicConstraints=critical,CA:TRUE
keyUsage=critical,keyCertSign
subjectKeyIdentifier=hash
[leaf]
basicConstraints=CA:FALSE
subjectAltName=${HOSTS.map((h) => `DNS:${h}`).join(",")}
extendedKeyUsage=serverAuth
`,
  );
  const ssl = (...args) => execFileSync("openssl", args, { cwd: dir, stdio: "pipe" });
  ssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem", "-days", "2", "-config", "openssl.cnf", "-extensions", "ca");
  ssl("req", "-newkey", "rsa:2048", "-nodes", "-keyout", "leaf.key", "-out", "leaf.csr", "-config", "openssl.cnf");
  ssl("x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "leaf.pem", "-days", "2", "-extfile", "openssl.cnf", "-extensions", "leaf");
  return { ca: p("ca.pem"), key: readFileSync(p("leaf.key")), cert: readFileSync(p("leaf.pem")) };
}

/**
 * The files Google has. Each: { id, name, parent, mimeType?, content?, modified?, created?,
 * public?, resourceKey?, canDownload?, target?, quota? }.
 */
export class Drive {
  items = new Map();
  /** Every request, for checking what was (and wasn't) asked. */
  requests = [];
  /** Bytes per second for each file being sent; 0 is as fast as possible. */
  throttle = 0;

  add(item) {
    const file = {
      mimeType: "video/mp4",
      modified: "2026-12-01T10:00:00.000Z",
      created: "2026-12-01T10:00:00.000Z",
      public: false,
      canDownload: true,
      ...item,
    };
    if (typeof file.content === "string") file.content = Buffer.from(file.content);
    // A big file, different all the way through so a piece in the wrong place is noticed.
    if (file.fill) {
      file.content = Buffer.allocUnsafe(file.fill);
      for (let i = 0; i + 4 <= file.fill; i += 4) file.content.writeUInt32LE((i * 2654435761) >>> 0, i);
      delete file.fill;
    }
    if (file.content) file.md5 = createHash("md5").update(file.content).digest("hex");
    this.items.set(file.id, file);
    return file;
  }

  /** Public if it, or a folder above it, is. */
  isPublic(file) {
    for (let f = file; f; f = this.items.get(f.parent)) if (f.public) return true;
    return false;
  }

  visible(file, who, keys) {
    if (!file) return false;
    if (who !== EDITOR && !this.isPublic(file)) return false;
    return !file.resourceKey || keys.get(file.id) === file.resourceKey;
  }

  view(file) {
    const native = file.mimeType.startsWith("application/vnd.google-apps.");
    return {
      id: file.id,
      name: file.name,
      mimeType: file.mimeType,
      parents: file.parent ? [file.parent] : [],
      trashed: false,
      createdTime: file.created,
      modifiedTime: file.modified,
      ...(file.driveId ? { driveId: file.driveId } : {}),
      ...(file.resourceKey ? { resourceKey: file.resourceKey } : {}),
      ...(native ? {} : { size: String(file.size ?? file.content.length), md5Checksum: file.md5 }),
      ...(file.target
        ? { shortcutDetails: { targetId: file.target, targetMimeType: this.items.get(file.target)?.mimeType ?? "video/mp4" } }
        : {}),
      capabilities: { canDownload: file.canDownload },
    };
  }
}

const fail = (res, code, reason, message = reason) => {
  res.writeHead(code, { "content-type": "application/json" });
  res.end(JSON.stringify({ error: { code, message, errors: [{ domain: "global", reason, message }] } }));
};
const json = (res, body) => {
  res.writeHead(200, { "content-type": "application/json" });
  res.end(JSON.stringify(body));
};

async function send(drive, file, req, res) {
  const range = /^bytes=(\d+)-(\d*)$/.exec(req.headers.range ?? "");
  const start = range ? Number(range[1]) : 0;
  const end = range?.[2] ? Math.min(Number(range[2]), file.content.length - 1) : file.content.length - 1;
  const body = file.content.subarray(start, end + 1);
  res.writeHead(range ? 206 : 200, {
    "content-type": file.mimeType,
    "content-length": body.length,
    ...(range ? { "content-range": `bytes ${start}-${end}/${file.content.length}` } : {}),
  });
  if (!drive.throttle) return res.end(body);
  const step = Math.max(1, Math.floor(drive.throttle / 20));
  for (let at = 0; at < body.length && !res.destroyed; at += step) {
    res.write(body.subarray(at, at + step));
    await new Promise((r) => setTimeout(r, 50));
  }
  res.end();
}

async function handle(drive, req, res) {
  const url = new URL(req.url, `https://${req.headers.host}`);
  let body = "";
  for await (const chunk of req) body += chunk;

  if (url.pathname === "/token") {
    // A service account signs its own request; a person's sign-in is refreshed.
    const grant = new URLSearchParams(body).get("grant_type") ?? "";
    drive.requests.push({ kind: "token", grant });
    if (grant.includes("jwt-bearer")) return json(res, { access_token: ROBOT, token_type: "Bearer", expires_in: 3600 });
    if (drive.signInExpired) {
      res.writeHead(400, { "content-type": "application/json" });
      return res.end(JSON.stringify({ error: "invalid_grant", error_description: "Token has been expired or revoked." }));
    }
    return json(res, { access_token: EDITOR, refresh_token: "refresh-secret", token_type: "Bearer", expires_in: 3600 });
  }

  const who = (req.headers.authorization ?? "").replace("Bearer ", "");
  const keys = new Map(
    String(req.headers["x-goog-drive-resource-keys"] ?? "")
      .split(",")
      .filter(Boolean)
      .map((k) => k.split("/")),
  );
  if (who !== EDITOR && who !== ROBOT) return fail(res, 401, "authError", "Invalid Credentials");
  if (req.method !== "GET") {
    drive.requests.push({ kind: "WRITE", method: req.method, path: url.pathname });
    return fail(res, 403, "insufficientPermissions");
  }

  if (url.pathname === "/drive/v3/about") return json(res, { user: { emailAddress: "editor@example.com" } });

  // Google hides what's in a Shared Drive from anyone who doesn't ask for it. Not checked for
  // file contents: rclone never says so there, in its own Shared Drive mode either.
  const says = (name) => url.searchParams.get(name) === "true";
  const one = /^\/drive\/v3\/files\/([^/]+)$/.exec(url.pathname);
  if (one) {
    const id = one[1];
    const media = url.searchParams.get("alt") === "media";
    drive.requests.push({ kind: media ? "media" : "get", id, who, range: req.headers.range });
    const file = drive.items.get(id);
    if (!drive.visible(file, who, keys) || (file.driveId && !media && !says("supportsAllDrives"))) return fail(res, 404, "notFound", `File not found: ${id}.`);
    if (!media) return json(res, drive.view(file));
    if (file.quota) return fail(res, 403, "downloadQuotaExceeded", "The download quota for this file has been exceeded.");
    if (!file.canDownload) return fail(res, 403, "cannotDownloadFile", "This file cannot be downloaded by the user.");
    return send(drive, file, req, res);
  }

  if (url.pathname === "/drive/v3/files") {
    const q = url.searchParams.get("q") ?? "";
    drive.requests.push({ kind: "list", q, who });
    const parents = [...q.matchAll(/'([^']+)' in parents/g)].map((m) => m[1]);
    const name = /name='((?:[^'\\]|\\.)*)'/.exec(q)?.[1]?.replace(/\\(.)/g, "$1");
    const found = [...drive.items.values()]
      .filter((f) => parents.includes(f.parent) && drive.visible(drive.items.get(f.parent), who, keys))
      .filter((f) => !f.driveId || (says("supportsAllDrives") && says("includeItemsFromAllDrives")))
      .filter((f) => name === undefined || f.name.toLowerCase() === name.toLowerCase());
    const from = Number(url.searchParams.get("pageToken") ?? 0);
    const size = drive.pageSize ?? 1000;
    return json(res, {
      files: found.slice(from, from + size).map((f) => drive.view(f)),
      incompleteSearch: false,
      ...(from + size < found.length ? { nextPageToken: String(from + size) } : {}),
    });
  }
  return fail(res, 404, "notFound", url.pathname);
}

export async function startFakeGoogle(dir) {
  const drive = new Drive();
  const { ca, key, cert } = certificate(dir);
  const listen = (server) => new Promise((r) => server.listen(0, "127.0.0.1", () => r(server.address().port)));

  const site = https.createServer({ key, cert }, (req, res) => {
    handle(drive, req, res).catch((e) => (res.headersSent ? res.destroy() : fail(res, 500, "backendError", String(e))));
  });
  const sitePort = await listen(site);

  const sockets = new Set();
  const proxy = http.createServer((_req, res) => res.writeHead(403).end());
  proxy.on("connect", (req, socket, head) => {
    const [host] = req.url.split(":");
    if (!HOSTS.includes(host) || drive.offline) {
      socket.end("HTTP/1.1 502 Bad Gateway\r\n\r\n");
      return;
    }
    const upstream = net.connect(sitePort, "127.0.0.1", () => {
      socket.write("HTTP/1.1 200 OK\r\n\r\n");
      if (head.length) upstream.write(head);
      upstream.pipe(socket).pipe(upstream);
    });
    for (const s of [socket, upstream]) {
      sockets.add(s);
      s.on("error", () => {});
      s.on("close", () => {
        sockets.delete(s);
        socket.destroy();
        upstream.destroy();
      });
    }
  });
  const proxyPort = await listen(proxy);

  return {
    drive,
    ca,
    proxy: `http://127.0.0.1:${proxyPort}`,
    /** Drops every open connection, like a network going away. */
    cut: () => sockets.forEach((s) => s.destroy()),
    stop: () => {
      sockets.forEach((s) => s.destroy());
      proxy.close();
      site.close();
    },
  };
}

/** A service account key that works only here. */
export function fakeServiceAccount() {
  const { privateKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
  return {
    type: "service_account",
    project_id: "fake",
    private_key_id: randomBytes(8).toString("hex"),
    private_key: privateKey.export({ type: "pkcs8", format: "pem" }),
    client_email: "robot@fake.iam.gserviceaccount.com",
    client_id: "1",
    token_uri: "https://oauth2.googleapis.com/token",
  };
}
