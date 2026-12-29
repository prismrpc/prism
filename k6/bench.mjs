#!/usr/bin/env node
// Runs the benchmark against simulated providers, and compares two versions of Prism.
// See k6/README.md, or run it with --help.

import { spawn, spawnSync } from 'node:child_process';
import { closeSync, existsSync, mkdirSync, mkdtempSync, openSync, readFileSync } from 'node:fs';
import { rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { availableParallelism, cpus, tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const PROVIDER_PORT = 4100;
const PORT = 4200;
const PROVIDERS = 3;
/** The usual time of each provider. The first one is the fastest. */
const LATENCIES = [20, 25, 30];
/** With fewer rounds, noise looks like a difference. */
const MIN_ROUNDS = 3;

/**
 * `mix` and `rate` say what is requested, `settings` is added to the configuration of Prism, and
 * `faults` changes the providers, see crates/bench-provider.
 */
const SCENARIOS = {
  app: { about: 'Wallets, dashboards and bots', mix: 'app', rate: 500 },
  indexer: { about: 'Blocks, receipts and logs of the whole chain', mix: 'indexer', rate: 200 },

  slow: {
    about: 'Fastest provider needs 1.5 s for 5 % of the answers',
    mix: 'app',
    rate: 500,
    faults: [{ slow: 0.05 }],
  },
  hanging: {
    about: 'Fastest provider does not answer 1 % of the requests',
    mix: 'app',
    rate: 500,
    faults: [{ hang: 0.01 }],
  },
  failing: {
    about: 'Fastest provider fails for 20 % of the requests',
    mix: 'app',
    rate: 500,
    faults: [{ fail: 0.2 }],
  },
  outage: {
    about: 'Fastest provider is down for a third of the time',
    mix: 'app',
    rate: 500,
    outage: true,
  },
  limited: {
    about: 'Every provider allows 200 requests per second',
    mix: 'app',
    rate: 500,
    faults: [{ limit: 200 }, { limit: 200 }, { limit: 200 }],
  },
  'limited-scoring': {
    about: 'The same with scoring',
    mix: 'app',
    rate: 500,
    faults: [{ limit: 200 }, { limit: 200 }, { limit: 200 }],
    settings: '[scoring]\nenabled = true',
  },

  'no-checks': {
    about: 'indexer without checking the hashes of blocks',
    mix: 'indexer',
    rate: 200,
    settings: '[verification]\nenabled = false',
  },
  'checked-receipts': {
    about: 'indexer with verification.receipts and logs',
    mix: 'indexer',
    rate: 200,
    settings: '[verification]\nreceipts = true\nlogs = true',
  },
  consensus: {
    about: 'indexer with consensus of 2 out of 3 providers',
    mix: 'indexer',
    rate: 200,
    settings: '[consensus]\nenabled = true',
  },
  'consensus-hashes': {
    about: 'The same with compare_hashes',
    mix: 'indexer',
    rate: 200,
    settings: '[consensus]\nenabled = true\ncompare_hashes = true',
  },

  limit: { about: 'Most requests per second that Prism can answer', mix: 'app', isLimit: true },
};

const HELP = `Usage: node k6/bench.mjs [options]

  --server PATH      Prism to measure (default: target/release/server)
  --baseline PATH    Second version, to compare with
  --provider PATH    Simulated providers (default: target/release/bench-provider)
  --only A,B         Only these scenarios
  --rounds N         Runs of each scenario and version (default: 3)
  --duration N       Measured seconds of each run (default: 20)
  --warm-up N        Seconds before that (default: 10)
  --cores N          Processor cores for Prism, 0 for all of them (default: 2, only on Linux)
  --max-slowdown N   Percent from which on a version counts as slower (default: 10)
  --quick            1 round with 10 seconds, to try something

Scenarios:
${Object.entries(SCENARIOS)
  .map(([name, { about }]) => `  ${name.padEnd(17)}${about}`)
  .join('\n')}
`;

function readOptions() {
  const target = process.env.CARGO_TARGET_DIR ?? join(HERE, '..', 'target');
  const options = {
    server: join(target, 'release/server'),
    baseline: undefined,
    provider: join(target, 'release/bench-provider'),
    only: Object.keys(SCENARIOS),
    rounds: 3,
    duration: 20,
    warmUp: 10,
    cores: 2,
    maxSlowdown: 10,
  };
  const rest = process.argv.slice(2);
  while (rest.length > 0) {
    const name = rest.shift();
    if (name === '--help') {
      console.log(HELP);
      process.exit(0);
    } else if (name === '--quick') {
      Object.assign(options, { rounds: 1, duration: 10, warmUp: 5 });
    } else {
      const key = name.replace(/^--/, '').replace(/-(.)/g, (_, letter) => letter.toUpperCase());
      const value = rest.shift();
      if (!(key in options) || value === undefined) fail(`Unknown option ${name}\n\n${HELP}`);
      if (key === 'only') options.only = value.split(',');
      else options[key] = typeof options[key] === 'number' ? Number(value) : resolve(value);
      if (Number.isNaN(options[key])) fail(`${name} needs a number`);
    }
  }
  const unknown = options.only.find((name) => !(name in SCENARIOS));
  if (unknown) fail(`Unknown scenario ${unknown}\n\n${HELP}`);
  for (const path of [options.server, options.baseline, options.provider]) {
    if (path && !existsSync(path)) fail(`${path} does not exist. Build it with cargo make load-test-build`);
  }
  if (spawnSync('k6', ['version']).error) fail('k6 is not installed, see k6/README.md');
  return options;
}

function fail(message) {
  console.error(message);
  process.exit(2);
}

const options = readOptions();
const folder = mkdtempSync(join(tmpdir(), 'prism-bench-'));
const running = new Set();
let isStopping = false;

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
const median = (list) => {
  const sorted = [...list].sort((a, b) => a - b);
  const middle = sorted.length >> 1;
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
};

/**
 * Splits the processor between Prism and everything else, so that the load generator does not slow
 * down Prism, and so that it can find the limit of Prism.
 */
function splitCores() {
  const all = availableParallelism();
  const siblings = (core) => {
    const path = `/sys/devices/system/cpu/cpu${core}/topology/thread_siblings_list`;
    const parts = readFileSync(path, 'utf8').trim().split(',');
    return parts.flatMap((part) => {
      const [from, to = from] = part.split('-').map(Number);
      return Array.from({ length: to - from + 1 }, (_, i) => from + i);
    });
  };
  if (options.cores === 0) return undefined;
  if (process.platform !== 'linux' || spawnSync('taskset', ['--version']).error) {
    console.log('Prism shares the processor with the load generator, because this needs taskset');
    return undefined;
  }
  const prism = [];
  const taken = new Set();
  for (let core = 0; core < all && prism.length < options.cores; core++) {
    if (taken.has(core)) continue;
    prism.push(core);
    siblings(core).forEach((sibling) => taken.add(sibling));
  }
  const others = Array.from({ length: all }, (_, core) => core).filter((core) => !taken.has(core));
  if (others.length < options.cores) {
    fail('There are not enough processor cores. Use --cores 0 to share them');
  }
  return { prism: prism.join(','), others: others.join(',') };
}
const cores = splitCores();

function start(path, args, { on, env, log }) {
  const [command, all] = cores ? ['taskset', ['-c', cores[on], path, ...args]] : [path, args];
  const output = openSync(log, 'w');
  const child = spawn(command, all, {
    cwd: folder,
    env: { ...process.env, ...env },
    stdio: ['ignore', output, output],
  });
  closeSync(output);
  running.add(child);
  child.done = new Promise((done) => {
    child.on('exit', (code) => {
      running.delete(child);
      done(code);
    });
  });
  return child;
}

async function stop(child) {
  if (!running.has(child)) return;
  child.kill('SIGINT');
  const timer = setTimeout(() => child.kill('SIGKILL'), 10_000);
  await child.done;
  clearTimeout(timer);
}

function cleanUp() {
  running.forEach((child) => child.kill('SIGKILL'));
  rmSync(folder, { recursive: true, force: true });
}
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    isStopping = true;
    cleanUp();
    process.exit(130);
  });
}

async function waitFor(what, child, log, isReady) {
  for (let i = 0; i < 600; i++) {
    if (!running.has(child)) break;
    if (await isReady().catch(() => false)) return;
    await sleep(100);
  }
  throw new Error(`${what} did not start:\n${readFileSync(log, 'utf8').slice(-2000)}`);
}

/** Otherwise, the requests could go to another server that is still running. */
function checkPort(port) {
  return new Promise((done, failed) => {
    const server = createServer();
    server.once('error', () => failed(new Error(`Port ${port} is in use`)));
    server.listen(port, '127.0.0.1', () => server.close(done));
  });
}

const provider = (number) => `http://127.0.0.1:${PROVIDER_PORT + 2 * number}`;

async function setFaults(number, faults = {}) {
  const response = await fetch(`${provider(number)}/faults`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ latency_ms: LATENCIES[number], ...faults }),
  });
  if (!response.ok) throw new Error(`Provider ${number}: ${await response.text()}`);
}

async function calls() {
  const all = Array.from({ length: PROVIDERS }, (_, number) => fetch(`${provider(number)}/stats`));
  const stats = await Promise.all(all.map(async (response) => (await response).json()));
  const sum = (key) => stats.reduce((total, item) => total + item[key], 0);
  return { calls: sum('calls'), bytes: sum('bytes'), limited: sum('limited') };
}

/** Only what is needed to connect. Everything else has its default, as for a new user. */
function configuration(settings = '') {
  const providers = LATENCIES.map(
    (_, number) => `[[upstreams.providers]]
name = "provider-${number + 1}"
chain_id = 1337
https_url = "${provider(number)}"
wss_url = "ws://127.0.0.1:${PROVIDER_PORT + 2 * number + 1}"
weight = 1
timeout_seconds = 30
circuit_breaker_threshold = 2
circuit_breaker_timeout_seconds = 1
`,
  );
  return `[server]
bind_address = "127.0.0.1"
bind_port = ${PORT}

${providers.join('\n')}
[logging]
level = "warn"
format = "pretty"

${settings}
`;
}

/** Seconds of processor time and the highest memory in MB, or nothing if this is not Linux. */
function usage({ pid }) {
  const path = `/proc/${pid}`;
  if (!existsSync(path)) return {};
  const fields = readFileSync(`${path}/stat`, 'utf8').split(') ')[1].split(' ');
  const peak = /VmHWM:\s+(\d+)/.exec(readFileSync(`${path}/status`, 'utf8'));
  return { cpu: (Number(fields[11]) + Number(fields[12])) / 100, memory: Number(peak[1]) / 1024 };
}

/** Sends requests, and returns what k6 has measured. */
async function load(mix, rate, seconds, offset) {
  const result = join(folder, 'result.json');
  const log = join(folder, 'k6.log');
  rmSync(result, { force: true });
  const env = {
    PRISM_URL: `http://127.0.0.1:${PORT}/`,
    INDEX: join(folder, 'index.json'),
    RESULT: result,
    MIX: mix,
    RATE: String(Math.round(rate)),
    DURATION: `${seconds}s`,
    OFFSET: String(offset),
  };
  const script = join(HERE, 'scenarios/benchmark.js');
  await start('k6', ['run', '--quiet', '--no-usage-report', script], { on: 'others', env, log }).done;
  if (isStopping) await new Promise(() => {});
  if (!existsSync(result)) throw new Error(`k6 failed:\n${readFileSync(log, 'utf8').slice(-2000)}`);
  return JSON.parse(readFileSync(result, 'utf8'));
}

/** Runs one scenario with new providers and a new server. */
async function run(server, scenario) {
  for (let port = PROVIDER_PORT; port < PROVIDER_PORT + 2 * PROVIDERS; port++) await checkPort(port);
  await checkPort(PORT);
  const providerLog = join(folder, 'provider.log');
  const args = ['--providers', PROVIDERS, '--port', PROVIDER_PORT, '--index', join(folder, 'index.json')];
  const providers = start(options.provider, args.map(String), { on: 'others', log: providerLog });
  let prism;
  try {
    await waitFor('The simulated providers', providers, providerLog, async () =>
      readFileSync(providerLog, 'utf8').includes('ready'),
    );
    await Promise.all(LATENCIES.map((_, number) => setFaults(number, scenario.faults?.[number])));

    const config = join(folder, 'prism.toml');
    writeFileSync(config, configuration(scenario.settings));
    const log = join(folder, 'prism.log');
    prism = start(server, [], { on: 'prism', env: { PRISM_CONFIG: config, RUST_LOG: 'warn' }, log });
    await waitFor('Prism', prism, log, async () => (await fetch(`http://127.0.0.1:${PORT}/health`)).ok);
    await sleep(1000);

    if (scenario.isLimit) return { limit: await findLimit(scenario.mix) };

    await load(scenario.mix, scenario.rate, options.warmUp, 1_000_000);
    const [callsBefore, usageBefore] = [await calls(), usage(prism)];
    const timers = [];
    if (scenario.outage) {
      const third = (options.duration * 1000) / 3;
      timers.push(setTimeout(() => setFaults(0, { down: true }), third));
      timers.push(setTimeout(() => setFaults(0), 2 * third));
    }
    const result = await load(scenario.mix, scenario.rate, options.duration, 0);
    timers.forEach(clearTimeout);
    const [callsAfter, usageAfter] = [await calls(), usage(prism)];
    return {
      ...result,
      calls: (callsAfter.calls - callsBefore.calls) / result.count,
      kilobytes: (callsAfter.bytes - callsBefore.bytes) / result.count / 1024,
      limited: callsAfter.limited - callsBefore.limited,
      cpu: usageAfter.cpu && ((usageAfter.cpu - usageBefore.cpu) * 1000) / result.count,
      memory: usageAfter.memory,
    };
  } finally {
    if (prism) await stop(prism);
    await stop(providers);
  }
}

/** Searches the highest rate at which almost no request is dropped, wrong or slow. */
async function findLimit(mix) {
  let [works, fails] = [0, Infinity];
  let offset = 0;
  await load(mix, 500, 5, 5_000_000);
  while (fails / Math.max(works, 1) > 1.07) {
    const rate = fails === Infinity ? Math.max(1000, works * 2) : (works + fails) / 2;
    const { count, dropped, wrong, p99 } = await load(mix, rate, 6, offset);
    offset += Math.ceil(rate * 6);
    const isFine = dropped < 0.01 * rate * 6 && wrong < 0.001 * count && p99 < 250;
    if (isFine) works = rate;
    else fails = rate;
    if (fails < 100) break;
  }
  return works;
}

const COLUMNS = [
  ['from cache', 'ms', (r) => r.p50Cached],
  ['from provider', 'ms', (r) => r.p50Fetched],
  ['95 %', 'ms', (r) => r.p95],
  ['99 %', 'ms', (r) => r.p99],
  ['wrong', '', (r) => r.wrong + r.dropped],
  ['cached', '%', (r) => r.cached * 100],
  ['calls', '', (r) => r.calls],
  ['CPU', 'ms', (r) => r.cpu],
  ['memory', 'MB', (r) => r.memory],
];

function format(value) {
  if (value === undefined) return '-';
  if (Number.isInteger(value)) return String(value);
  return value.toFixed(value < 10 ? 2 : value < 100 ? 1 : 0);
}

/**
 * A version is only slower if the difference is larger than the limit, larger than 0.1 ms, and if
 * even its best run is worse than the worst run of the other one. Everything else is noise.
 */
function slowdowns(baseline, current) {
  const share = (runs) => median(runs.map((r) => (r.limit ? 0 : (r.wrong + r.dropped) / r.count)));
  const [wrongBefore, wrongNow] = [share(baseline), share(current)];
  if (wrongNow > wrongBefore + 0.001) return [`${(wrongNow * 100).toFixed(1)} % wrong answers`];
  // Errors are fast, and a version that does not know a method cannot be compared
  if (wrongBefore > wrongNow + 0.001) return [];
  const checks = [
    ['time from the cache', (r) => r.p50Cached, 0.05],
    ['time from a provider', (r) => r.p50Fetched, 0.1],
    ['time of 95 %', (r) => r.p95, 0.1],
    ['processor time', (r) => r.cpu, 0.02],
    ['memory', (r) => r.memory, 10],
    ['limit', (r) => r.limit && 1_000_000 / r.limit, 0],
  ];
  return checks.flatMap(([name, read, least]) => {
    const [old, now] = [baseline.map(read), current.map(read)];
    if (old.concat(now).some((value) => value === undefined)) return [];
    const difference = median(now) - median(old);
    const percent = (difference / median(old)) * 100;
    const isClear = Math.min(...now) > Math.max(...old);
    if (percent <= options.maxSlowdown || difference <= least || !isClear) return [];
    return [`${name} +${percent.toFixed(0)} %`];
  });
}

function table(rows) {
  const widths = rows[0].map((_, column) => Math.max(...rows.map((row) => row[column].length)));
  const line = (row) => `| ${row.map((cell, i) => cell.padEnd(widths[i])).join(' | ')} |`;
  return [line(rows[0]), line(widths.map((width) => '-'.repeat(width))), ...rows.slice(1).map(line)];
}

function report(results, versions) {
  const lines = [];
  const problems = [];
  const names = options.only.filter((name) => !SCENARIOS[name].isLimit);
  if (names.length > 0) {
    const title = ([name, unit]) => (unit ? `${name} (${unit})` : name);
    const rows = [['scenario', 'version', ...COLUMNS.map(title)]];
    for (const name of names) {
      for (const version of versions) {
        const runs = results[name][version];
        const cells = COLUMNS.map(([, , read]) => {
          const values = runs.map(read);
          return format(values.includes(undefined) ? undefined : median(values));
        });
        rows.push([name, version, ...cells]);
      }
    }
    lines.push(...table(rows), '');
  }
  if (options.only.includes('limit')) {
    const rows = [['version', 'requests per second']];
    for (const version of versions) {
      rows.push([version, String(Math.round(median(results.limit[version].map((r) => r.limit))))]);
    }
    const on = cores ? `${options.cores} processor cores` : 'all processor cores';
    lines.push(`Limit with ${on} for Prism:`, '', ...table(rows), '');
  }
  if (versions.length > 1) {
    const isWrong = (name) => results[name].baseline.some((r) => r.wrong + r.dropped > 0.001 * r.count);
    const skipped = names.filter(isWrong);
    if (skipped.length > 0) {
      lines.push(`The baseline has wrong answers, so its times are not compared: ${skipped.join(', ')}`, '');
    }
  }
  for (const name of options.only) {
    const { baseline, current } = results[name];
    if (baseline) problems.push(...slowdowns(baseline, current).map((text) => `${name}: ${text}`));
  }
  if (versions.length > 1 && options.rounds < MIN_ROUNDS) {
    lines.push(`Not compared, because this needs at least ${MIN_ROUNDS} rounds`);
    problems.length = 0;
  } else if (versions.length > 1) {
    const title = `Clearly worse than the baseline (more than ${options.maxSlowdown} %):`;
    lines.push(...(problems.length > 0 ? [title, ...problems.map((p) => `- ${p}`)] : ['Not worse than the baseline']));
  }
  return { text: lines.join('\n'), problems };
}

const servers = { baseline: options.baseline, current: options.server };
if (!options.baseline) delete servers.baseline;
const versions = Object.keys(servers);
const results = {};
const startedAt = new Date();
try {
  for (const name of options.only) {
    results[name] = Object.fromEntries(versions.map((version) => [version, []]));
    for (let round = 0; round < options.rounds; round++) {
      // Another version is first in every round
      const order = round % 2 ? [...versions].reverse() : versions;
      for (const version of order) {
        const result = await run(servers[version], SCENARIOS[name]);
        results[name][version].push(result);
        const text = result.limit
          ? `${Math.round(result.limit)} requests per second`
          : `from cache ${format(result.p50Cached)} ms, from provider ${format(result.p50Fetched)} ms, 95 % ${format(result.p95)} ms, wrong ${result.wrong}, dropped ${result.dropped}`;
        console.log(`${name} ${round + 1}/${options.rounds} ${version}: ${text}`);
      }
    }
  }
} catch (error) {
  console.error(error.message);
  cleanUp();
  process.exit(1);
}
cleanUp();

const { text, problems } = report(results, versions);
console.log(`\n${text}`);
const target = join(HERE, 'results');
mkdirSync(target, { recursive: true });
const file = join(target, `${startedAt.toISOString().slice(0, 19).replaceAll(':', '-')}.json`);
const machine = { processor: cpus()[0]?.model, cores: cpus().length };
writeFileSync(file, JSON.stringify({ startedAt, options, machine, results }, null, 1));
console.log(`\nAll numbers: ${file}`);
process.exit(problems.length > 0 ? 1 : 0);
