// Realistic requests against simulated providers. Started by k6/bench.mjs, not directly.
//
// The requests only depend on the number of the iteration. So every version gets the same ones,
// in the same order.

import http from 'k6/http';
import exec from 'k6/execution';
import { Counter, Rate, Trend } from 'k6/metrics';
import { SharedArray } from 'k6/data';

const URL = __ENV.PRISM_URL;
const OFFSET = Number(__ENV.OFFSET || 0);
const RATE = Number(__ENV.RATE);

const index = new SharedArray('index', () => [JSON.parse(open(__ENV.INDEX))]);
const blocks = new SharedArray('blocks', () => JSON.parse(open(__ENV.INDEX)).blocks);
const { first: FIRST, contracts, topic: TOPIC } = (({ first, contracts, topic }) => ({
  first,
  contracts,
  topic,
}))(index[0]);

const hex = (number) => `0x${number.toString(16)}`;

/** Pseudo-random numbers from 0 to 1 that only depend on the seed (mulberry32). */
function generator(seed) {
  let state = (seed * 0x9e3779b1) | 0;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** What the request functions get. */
class Context {
  constructor(seed, head) {
    this.random = generator(seed);
    this.head = head;
  }

  below(limit) {
    return Math.floor(this.random() * limit);
  }

  /** One of the newest blocks. */
  recent() {
    return this.head - this.below(10);
  }

  /** Any block that is final. */
  old() {
    return FIRST + this.below(this.head - FIRST - 64);
  }

  transaction(number) {
    const { transactions } = blocks[number - FIRST];
    return transactions[this.below(transactions.length)];
  }

  /** Few contracts get most of the requests. */
  contract() {
    return contracts[this.below(2 ** (1 + this.below(7)))];
  }

  address() {
    let text = '0x';
    for (let i = 0; i < 40; i++) text += this.below(16).toString(16);
    return text;
  }

  logs(from, to) {
    const filter = { fromBlock: hex(from), toBlock: hex(to), address: this.contract() };
    return ['eth_getLogs', [{ ...filter, topics: [TOPIC] }]];
  }
}

const call = (c) => [
  'eth_call',
  [{ to: c.contract(), data: `0x70a08231${c.address().slice(2).padStart(64, '0')}` }, 'latest'],
];
const receipt = (c, number) => ['eth_getTransactionReceipt', [c.transaction(number)]];

/** Share of each request, and the request. */
const MIXES = {
  // Wallets, dashboards and bots: mostly state and the newest blocks
  app: [
    [30, call],
    [10, (c) => ['eth_getBalance', [c.address(), 'latest']]],
    [8, () => ['eth_blockNumber', []]],
    [8, () => ['eth_getBlockByNumber', ['latest', false]]],
    [8, (c) => ['eth_getBlockByNumber', [hex(c.recent()), true]]],
    [12, (c) => receipt(c, c.recent())],
    [5, (c) => ['eth_getTransactionByHash', [c.transaction(c.recent())]]],
    [6, (c) => c.logs(c.head - 9, c.head)],
    [2, () => ['eth_gasPrice', []]],
    [2, () => ['eth_feeHistory', ['0x14', 'latest', [25, 75]]]],
    [2, (c) => ['eth_getCode', [c.contract(), 'latest']]],
    [1, (c) => ['eth_getTransactionCount', [c.address(), 'latest']]],
    [1, (c) => ['eth_estimateGas', [{ from: c.address(), to: c.contract(), data: '0x' }]]],
    [5, (c) => Array.from({ length: 10 }, (_, i) => (i % 2 ? receipt(c, c.recent()) : call(c)))],
  ],
  // Indexers and backfills: blocks, receipts and logs from the whole chain
  indexer: [
    [20, (c) => ['eth_getBlockByNumber', [hex(c.old()), true]]],
    [5, (c) => ['eth_getBlockByHash', [blocks[c.old() - FIRST].hash, false]]],
    [15, (c) => ['eth_getBlockReceipts', [hex(c.old())]]],
    [
      25,
      (c) => {
        const from = c.old();
        return c.logs(from, Math.min(from + c.below(100), c.head));
      },
    ],
    [20, (c) => receipt(c, c.old())],
    [15, (c) => ['eth_getTransactionByHash', [c.transaction(c.old())]]],
  ],
};
const mix = MIXES[__ENV.MIX];
const total = mix.reduce((sum, [weight]) => sum + weight, 0);

const time = new Trend('time', true);
// The two are very different, so the median of both together says little
const timeCached = new Trend('time_cached', true);
const timeFetched = new Trend('time_fetched', true);
const wrong = new Counter('wrong');
const cached = new Rate('cached');

const METHODS = [
  'batch',
  'eth_blockNumber',
  'eth_call',
  'eth_estimateGas',
  'eth_feeHistory',
  'eth_gasPrice',
  'eth_getBalance',
  'eth_getBlockByHash',
  'eth_getBlockByNumber',
  'eth_getBlockReceipts',
  'eth_getCode',
  'eth_getLogs',
  'eth_getTransactionByHash',
  'eth_getTransactionCount',
  'eth_getTransactionReceipt',
];

export const options = {
  scenarios: {
    benchmark: {
      executor: 'constant-arrival-rate',
      rate: RATE,
      timeUnit: '1s',
      duration: __ENV.DURATION,
      preAllocatedVUs: Math.min(1000, Math.max(50, Math.ceil(RATE / 10))),
      maxVUs: 2000,
      gracefulStop: '35s',
    },
  },
  summaryTrendStats: ['count', 'avg', 'med', 'p(95)', 'p(99)', 'max'],
  // k6 only reports the numbers for one tag if there is a threshold for it
  thresholds: Object.fromEntries(METHODS.map((name) => [`time{method:${name}}`, ['max>=0']])),
};

export function setup() {
  const body = JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'eth_blockNumber', params: [] });
  const headers = { 'Content-Type': 'application/json' };
  return { head: Number(http.post(URL, body, { headers }).json('result')) };
}

export default function ({ head }) {
  const c = new Context(OFFSET + exec.scenario.iterationInTest, head);
  let rest = c.random() * total;
  const [, build] = mix.find(([weight]) => (rest -= weight) < 0) || mix[0];
  const request = build(c);
  const isBatch = Array.isArray(request[0]);
  const rpc = ([method, params], id) => ({ jsonrpc: '2.0', id, method, params });
  const body = JSON.stringify(isBatch ? request.map(rpc) : rpc(request, 1));
  const tags = { method: isBatch ? 'batch' : request[0] };

  const headers = { 'Content-Type': 'application/json' };
  const answer = http.post(URL, body, { headers, timeout: '30s' });
  const text = answer.body || '';
  const isRight =
    answer.status === 200 && !text.includes('"error":') && !text.includes('"result":null');
  if (!isRight) {
    wrong.add(1, tags);
    if (__ENV.VERBOSE) console.log(`${answer.status} ${body.slice(0, 200)} ${text.slice(0, 200)}`);
  }
  time.add(answer.timings.duration, tags);
  if (!isBatch && isRight) {
    const isCached = ['FULL', 'EMPTY'].includes(answer.headers['X-Cache-Status']);
    cached.add(isCached);
    (isCached ? timeCached : timeFetched).add(answer.timings.duration);
  }
}

export function handleSummary({ metrics }) {
  const pick = ({ count, avg, med, max, 'p(95)': p95, 'p(99)': p99 }) => ({
    count,
    avg,
    p50: med,
    p95,
    p99,
    max,
  });
  const methods = METHODS.map((name) => [name, metrics[`time{method:${name}}`]])
    .filter(([, metric]) => metric && metric.values.count > 0)
    .map(([name, metric]) => [name, pick(metric.values)]);
  const count = (name) => (metrics[name] ? metrics[name].values.count : 0);
  const result = {
    ...pick(metrics.time.values),
    wrong: count('wrong'),
    dropped: count('dropped_iterations'),
    cached: metrics.cached ? metrics.cached.values.rate : 0,
    p50Cached: metrics.time_cached ? metrics.time_cached.values.med : undefined,
    p50Fetched: metrics.time_fetched ? metrics.time_fetched.values.med : undefined,
    methods: Object.fromEntries(methods),
  };
  return { [__ENV.RESULT]: JSON.stringify(result) };
}
