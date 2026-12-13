// Drives Minecraft Console Client (MCC), a headless client that still
// speaks the 1.4.6 to 1.6.4 protocol, through the same check as play.mjs:
// join, chat, and wait for the server to echo the chat back.
//
//   node mcc.mjs <path to MinecraftClient> <host:port> <minecraft version>
import { spawn } from 'node:child_process';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [bin, address = '127.0.0.1:35565', version = '1.6.4'] = process.argv.slice(2);
if (!bin) {
  console.error('usage: node mcc.mjs <MinecraftClient> <host:port> <version>');
  process.exit(2);
}
const word = `tunnel-${Math.random().toString(36).slice(2, 8)}`;
// MCC writes MinecraftClient.ini into its working directory.
const cwd = mkdtempSync(join(tmpdir(), 'mcc-'));
const mcc = spawn(
  bin,
  ['TunnelBot', '-', address, `--MinecraftVersion=${version}`, '--EnableSentry=false', 'BasicIO-NoColor'],
  { cwd, stdio: ['pipe', 'pipe', 'pipe'] },
);

let done = false;
function finish(code, why) {
  if (done) return;
  done = true;
  console.log(code === 0 ? 'PASS' : `FAIL: ${why}`);
  try { mcc.stdin.write('/quit\n'); } catch {}
  setTimeout(() => { mcc.kill(); process.exit(code); }, 1000);
}
setTimeout(() => finish(1, 'took longer than 90 seconds'), 90_000).unref();

let output = '';
function read(chunk) {
  const text = chunk.toString();
  process.stdout.write(text.replace(/^/gm, '  mcc| '));
  output += text;
  if (output.includes(`<TunnelBot> ${word}`)) finish(0);
  if (/Connection has been lost|Login failed|Disconnected by Server|kicked/i.test(text)) {
    finish(1, 'MCC was disconnected (see its output above)');
  }
}
mcc.stdout.on('data', read);
mcc.stderr.on('data', read);
mcc.on('exit', (code) => finish(1, `MCC exited with ${code}`));

// Chat every few seconds until the echo arrives; the first lines may land
// before MCC has finished joining.
const timer = setInterval(() => {
  if (!done) mcc.stdin.write(`${word}\n`);
}, 4000);
timer.unref();
