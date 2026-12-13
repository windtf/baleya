// A real headless client: pings the server list, then joins, chats, and
// waits for the server to echo the chat back. Exits 0 only if all of it
// worked.
//
//   node play.mjs <host> <port> <minecraft version>
import mc from 'minecraft-protocol';
import mineflayer from 'mineflayer';

const [host = '127.0.0.1', portText = '35565', version = '1.21.1'] = process.argv.slice(2);
const port = Number(portText);
const word = `tunnel-${Math.random().toString(36).slice(2, 8)}`;

function fail(why) {
  console.error(`FAIL: ${why}`);
  process.exit(1);
}
setTimeout(() => fail('took longer than 90 seconds'), 90_000).unref();

const status = await mc.ping({ host, port, version }).catch((e) => fail(`ping: ${e.message}`));
const motd = typeof status.description === 'string' ? status.description : JSON.stringify(status.description);
console.log(`ping: ${status.version?.name} (protocol ${status.version?.protocol}), ${status.players?.online}/${status.players?.max} players, motd ${motd}`);
if (status.version?.name === 'Baleya') fail(`the join proxy refused us: ${motd}`);

const bot = mineflayer.createBot({ host, port, version, username: 'TunnelBot', auth: 'offline' });
bot.on('kicked', (reason) => fail(`kicked: ${typeof reason === 'string' ? reason : JSON.stringify(reason)}`));
bot.on('error', (e) => fail(`error: ${e.message}`));
bot.once('spawn', () => {
  const p = bot.entity.position;
  console.log(`spawned at ${p.x.toFixed(1)} ${p.y.toFixed(1)} ${p.z.toFixed(1)}`);
  bot.chat(word);
});
bot.on('messagestr', (text) => {
  if (!text.includes(word)) return;
  console.log(`chat came back: ${text}`);
  bot.quit();
  console.log('PASS');
  setTimeout(() => process.exit(0), 500);
});
