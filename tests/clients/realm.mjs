// A real headless player for the realm tests (crates/core/tests/realm_host.rs).
// On a creative, flat world without spawn protection:
//
//   node realm.mjs <host> <port> <version> build [block]
//     joins, places a block (gold by default) on the first free spot east
//     of itself, prints "PLACED x y z".
//   node realm.mjs <host> <port> <version> check <x> <y> <z> [block]
//     joins and checks the block at x y z (gold by default).
//   node realm.mjs <host> <port> <version> find [block]
//     joins and looks for the block (gold by default) within 16 blocks,
//     for a player who does not know where it was built.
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

// STAY=<seconds> keeps the player on that long after it passes, so a host
// watching its player count sees the visit.
const stay = Number(process.env.STAY ?? 0) * 1000;

function done(message) {
  passed = true;
  console.log(message);
  console.log('PASS');
  setTimeout(() => {
    bot.quit();
    setTimeout(() => process.exit(0), 500);
  }, stay);
}

bot.once('spawn', async () => {
  try {
    await bot.waitForChunksToLoad();
    const feet = bot.entity.position.floored();
    console.log(`spawned at ${feet.x} ${feet.y} ${feet.z} in ${bot.game.gameMode} mode`);
    if (mode === 'build') {
      const blockName = at[0] ?? 'gold_block';
      // The first free spot east of the player, on the ground.
      let target;
      let ground;
      for (let east = 2; east <= 8 && !target; east++) {
        const spot = feet.offset(east, 0, 0);
        const below = bot.blockAt(spot.offset(0, -1, 0));
        if (below?.boundingBox === 'block' && bot.blockAt(spot)?.name === 'air') {
          target = spot;
          ground = below;
        }
      }
      if (!target) fail('no free spot to build on');
      const item = bot.registry.itemsByName[blockName];
      if (!item) fail(`no such block: ${blockName}`);
      const Item = itemLoader(bot.registry);
      await bot.creative.setInventorySlot(36, new Item(item.id, 1));
      await bot.equip(item.id, 'hand');
      await bot.placeBlock(ground, vec3(0, 1, 0));
      // Wait until the server confirms it.
      for (let i = 0; i < 50 && bot.blockAt(target)?.name !== blockName; i++) {
        await bot.waitForTicks(2);
      }
      if (bot.blockAt(target)?.name !== blockName) fail('the server did not keep the block');
      done(`PLACED ${target.x} ${target.y} ${target.z}`);
    } else if (mode === 'kicked') {
      fail('joined, but expected to be turned away');
    } else if (mode === 'check') {
      const target = vec3(Number(at[0]), Number(at[1]), Number(at[2]));
      const blockName = at[3] ?? 'gold_block';
      const block = bot.blockAt(target);
      if (block?.name !== blockName) fail(`expected ${blockName} at ${target}, found ${block?.name}`);
      done(`FOUND ${blockName} at ${target}`);
    } else if (mode === 'find') {
      const blockName = at[0] ?? 'gold_block';
      const block = bot.findBlock({ matching: bot.registry.blocksByName[blockName].id, maxDistance: 16 });
      if (!block) fail(`no ${blockName} within 16 blocks of ${feet}`);
      done(`FOUND ${blockName} at ${block.position}`);
    } else {
      fail(`unknown mode ${mode}`);
    }
  } catch (e) {
    fail(e.stack ?? String(e));
  }
});
