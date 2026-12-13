// cli/check.js — Check whether a TikTok user is currently live.
// Usage: node cli/check.js <username>
//   e.g. node cli/check.js tv_asahi_news
//
// Exit codes:
//   0 = live
//   1 = not live
//   2 = error / user not found

const { dataPath } = require('../lib/data-dir');
require('dotenv').config({ path: dataPath('.env'), quiet: true });
if (!process.env.QUIET_LOGS) process.env.QUIET_LOGS = '1';
const { getProvider, parseChannelInput } = require('../lib/providers');
const stealth = require('../lib/stealth');
const { safeError } = require('../lib/utils');

async function main() {
  const { platform, username } = parseChannelInput(process.argv[2], 'tiktok');
  if (!username) {
    console.error('Usage: node cli/check.js <channel_or_url>');
    process.exitCode = 2;
    return;
  }

  try {
    stealth.assertStealthTransportAllowed(platform);
    const provider = getProvider(platform);
    const apiData = await provider.fetchLiveStatus(username);
    const summary = provider.buildSummary(username, apiData /* no streams */);
    console.log(JSON.stringify(summary, null, 2));
    process.exitCode = summary.live ? 0 : 1;
  } catch (err) {
    console.error('Error:', safeError(err));
    process.exitCode = 2;
  }
}

main();
