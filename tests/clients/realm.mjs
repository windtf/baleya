// A real headless player for the realm tests (crates/core/tests/realm_host.rs).
// On a creative, flat world without spawn protection:
//
//   node realm.mjs <host> <port> <version> build
//     joins, places a gold block next to itself, prints "PLACED x y z".
//   node realm.mjs <host> <port> <version> check <x> <y> <z>
//     joins and checks the block at x y z is gold.
//   node realm.mjs <host> <port> <version> kicked <words...>
//     expects to be turned away with a message that contains the words.
//
// Prints PASS and exits 0 only if all of it worked.
import mineflayer from 'mineflayer';
import itemLoader from 'prismarine-item';
import vec3 from 'vec3';

const [host, portText, version, mode, ...at] = process.argv.slice(2);
const port = Number(portText);

let passed = false;
function fail(why) {
  if (passed) return;
  console.error(`FAIL: ${why}`);
  process.exit(1);
}
setTimeout(() => fail('took longer than 120 seconds'), 120_000).unref();

const bot = mineflayer.createBot({ host, port, version, username: 'Builder', auth: 'offline' });
bot.on('kicked', (reason) => {
  const text = typeof reason === 'string' ? reason : JSON.stringify(reason);
  if (mode === 'kicked' && text.includes(at.join(' '))) {
    passed = true;
    console.log(`KICKED: ${text}`);
    console.log('PASS');
    setTimeout(() => process.exit(0), 100);
  } else {
    fail(`kicked: ${text}`);
  }
});
bot.on('error', (e) => fail(`error: ${e.message}`));

function done(message) {
  passed = true;
  console.log(message);
  console.log('PASS');
  bot.quit();
  setTimeout(() => process.exit(0), 500);
}

bot.once('spawn', async () => {
  try {
    await bot.waitForChunksToLoad();
    const feet = bot.entity.position.floored();
    console.log(`spawned at ${feet.x} ${feet.y} ${feet.z} in ${bot.game.gameMode} mode`);
    if (mode === 'build') {
      // Two blocks east of the player, on the ground.
      const ground = bot.blockAt(feet.offset(2, -1, 0));
      const target = feet.offset(2, 0, 0);
      if (!ground || ground.boundingBox !== 'block') fail(`no ground to build on at ${ground?.position}`);
      if (bot.blockAt(target)?.name !== 'air') fail(`${target} is not empty`);
      const gold = bot.registry.itemsByName.gold_block;
      const Item = itemLoader(bot.registry);
      await bot.creative.setInventorySlot(36, new Item(gold.id, 1));
      await bot.equip(gold.id, 'hand');
      await bot.placeBlock(ground, vec3(0, 1, 0));
      // Wait until the server confirms it.
      for (let i = 0; i < 50 && bot.blockAt(target)?.name !== 'gold_block'; i++) {
        await bot.waitForTicks(2);
      }
      if (bot.blockAt(target)?.name !== 'gold_block') fail('the server did not keep the block');
      done(`PLACED ${target.x} ${target.y} ${target.z}`);
    } else if (mode === 'kicked') {
      fail('joined, but expected to be turned away');
    } else if (mode === 'check') {
      const target = vec3(Number(at[0]), Number(at[1]), Number(at[2]));
      const block = bot.blockAt(target);
      if (block?.name !== 'gold_block') fail(`expected gold_block at ${target}, found ${block?.name}`);
      done(`FOUND gold_block at ${target}`);
    } else {
      fail(`unknown mode ${mode}`);
    }
  } catch (e) {
    fail(e.stack ?? String(e));
  }
});
