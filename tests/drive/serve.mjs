// Runs the stand-in Google (fake-google.mjs) as a program, for the Rust end-to-end tests and
// for trying the app by hand without a Google account.
//
//   node tests/drive/serve.mjs <scratch folder>
//
// The first line it prints is { proxy, ca, robot }. After that it takes one JSON command a
// line and answers each with one line:
//   {"add": {...}}        a file or folder (see Drive.add)
//   {"change": {id, ...}} other values for one that's there; {"remove": id} takes it away
//   {"set": {...}}        throttle, pageSize, offline, signInExpired
//   {"cut": true}         drops every open connection
//   {"requests": true}    everything asked so far, and forgets it
import { createInterface } from "node:readline";

import { fakeServiceAccount, startFakeGoogle } from "./fake-google.mjs";

const google = await startFakeGoogle(process.argv[2]);
const say = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);
say({ proxy: google.proxy, ca: google.ca, robot: fakeServiceAccount() });

const lines = createInterface({ input: process.stdin });
lines.on("line", (line) => {
  const command = JSON.parse(line);
  const { drive } = google;
  if (command.add) drive.add(command.add);
  if (command.change) drive.add({ ...drive.items.get(command.change.id), ...command.change });
  if (command.remove) drive.items.delete(command.remove);
  if (command.set) Object.assign(drive, command.set);
  if (command.cut) google.cut();
  say(command.requests ? drive.requests.splice(0) : { ok: true });
});
lines.on("close", () => {
  google.stop();
  process.exit(0);
});
