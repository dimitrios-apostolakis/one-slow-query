import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const EXPECTED_CUSTOMERS = 1000;
const REPEATS = [1, 2, 3];
const MODES = ['slow', 'fixed'];
export const PAYMENT_LIMIT_MS = 8000;
export const FIXED_PRODUCTS_P95_LIMIT_MS = 20;
const REQUIRED_MACHINE_NUMBERS = ['cpuCores', 'cpuThreads', 'memoryGb'];

const SQL_BY_MODE = {
  slow: 'SELECT count(*), coalesce(sum(amount_cents), 0)::bigint FROM payments WHERE customer_id::text = $1',
  fixed:
    'SELECT count(*), coalesce(sum(amount_cents), 0)::bigint FROM payments WHERE customer_id = $1',
};

function fail(message) {
  process.stderr.write(`${message}\n`);
  process.exit(1);
}

function nearestRank(values, percentile) {
  const sorted = [...values].sort((a, b) => a - b);
  const rank = Math.ceil((percentile / 100) * sorted.length);
  const index = Math.max(0, Math.min(sorted.length - 1, rank - 1));
  return Math.round(sorted[index]);
}

function roundTwo(value) {
  return Math.round(value * 100) / 100;
}

function toFiniteInt(raw, label, file) {
  const value = Number(raw);
  if (!Number.isFinite(value)) {
    fail(`Invalid ${label} value "${raw}" in ${file}.`);
  }
  return Math.round(value);
}

function parseK6Run(filePath, mode, repeat) {
  if (!fs.existsSync(filePath)) {
    fail(`Missing k6 output file: ${filePath}.`);
  }
  const lines = fs.readFileSync(filePath, 'utf8').split('\n');
  const entries = [];
  let lastTime = '';
  let sawStatusTags = false;
  let productsFailed = 0;
  let ordersRefused = 0;

  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed) {
      continue;
    }
    let obj;
    try {
      obj = JSON.parse(trimmed);
    } catch (err) {
      fail(`Invalid JSON line in ${filePath}: ${err.message}`);
    }
    if (obj.type !== 'Point' || obj.metric !== 'customer') {
      continue;
    }
    const tags = obj.data?.tags;
    if (!tags) {
      fail(`Customer point in ${filePath} is missing tags.`);
    }
    const okRaw = String(tags.ok);
    if (okRaw !== '0' && okRaw !== '1') {
      fail(`Invalid ok tag "${okRaw}" in ${filePath}.`);
    }
    const n = toFiniteInt(tags.n, 'n', filePath);
    const arriveMs = toFiniteInt(tags.arrive, 'arrive', filePath);
    const payMs = toFiniteInt(tags.pay, 'pay', filePath);
    const endMs = toFiniteInt(tags.end, 'end', filePath);
    const productsMs = toFiniteInt(tags.products, 'products', filePath);
    const orderMs = toFiniteInt(tags.order, 'order', filePath);
    const payDurationMs = Math.max(0, Math.round(Number(obj.data.value)));
    if (!Number.isFinite(payDurationMs)) {
      fail(`Invalid customer duration value in ${filePath}.`);
    }
    if (typeof obj.data.time === 'string' && obj.data.time > lastTime) {
      lastTime = obj.data.time;
    }

    const hasProductsStatus =
      Object.hasOwn(tags, 'productsStatus') && tags.productsStatus !== undefined;
    const hasOrderStatus =
      Object.hasOwn(tags, 'orderStatus') && tags.orderStatus !== undefined;
    if (hasProductsStatus || hasOrderStatus) {
      sawStatusTags = true;
    }
    if (!hasProductsStatus || String(tags.productsStatus) !== '200') {
      productsFailed += 1;
    }
    if (!hasOrderStatus || String(tags.orderStatus) !== '201') {
      ordersRefused += 1;
    }

    entries.push({
      n,
      row: [arriveMs, payMs, endMs, Number(okRaw), productsMs, orderMs],
      payDurationMs,
    });
  }

  if (entries.length !== EXPECTED_CUSTOMERS) {
    fail(
      `Run ${mode}-${repeat} in ${filePath} must contain exactly ${EXPECTED_CUSTOMERS} customers, got ${entries.length}.`,
    );
  }

  entries.sort((a, b) => a.row[0] - b.row[0] || a.n - b.n);

  const recordedAt = lastTime || new Date(fs.statSync(filePath).mtimeMs).toISOString();
  const customers = entries.map((entry) => entry.row);
  const payDurations = entries.map((entry) => entry.row[2] - entry.row[1]);
  const productsDurations = entries.map((entry) => entry.row[4]);
  const orderDurations = entries.map((entry) => entry.row[5]);
  const paid = customers.filter((row) => row[3] === 1).length;
  const failed = customers.length - paid;
  const lengthMs = customers.reduce((maxEnd, row) => Math.max(maxEnd, row[2]), 0);

  const summary = {
    paid,
    failed,
    payP50Ms: nearestRank(payDurations, 50),
    payP95Ms: nearestRank(payDurations, 95),
    payMaxMs: nearestRank(payDurations, 100),
    productsP95Ms: nearestRank(productsDurations, 95),
    orderP95Ms: nearestRank(orderDurations, 95),
    lengthMs,
  };
  if (sawStatusTags) {
    summary.productsFailed = productsFailed;
    summary.ordersRefused = ordersRefused;
  }

  return {
    mode,
    repeat,
    recordedAt,
    customers,
    summary,
  };
}

function collectPaymentsScan(node, totals) {
  if (!node || typeof node !== 'object') {
    return;
  }
  const loops = Number(node['Actual Loops'] ?? 1);
  const actualRows = Number(node['Actual Rows'] ?? 0);
  const removedByFilter = Number(node['Rows Removed by Filter'] ?? 0);
  const isPaymentsRelation = node['Relation Name'] === 'payments';
  const nodeType = String(node['Node Type'] ?? '');

  if (isPaymentsRelation && nodeType !== 'Bitmap Index Scan') {
    totals.rowsFound += actualRows * loops;
    totals.rowsRead += (actualRows + removedByFilter) * loops;
  }

  if (Array.isArray(node.Plans)) {
    for (const child of node.Plans) {
      collectPaymentsScan(child, totals);
    }
  }
}

function parsePlan(filePath, mode) {
  if (!fs.existsSync(filePath)) {
    fail(`Missing query plan file: ${filePath}.`);
  }
  const parsed = JSON.parse(fs.readFileSync(filePath, 'utf8'));
  const entry = Array.isArray(parsed) ? parsed[0] : parsed;
  if (!entry || !entry.Plan) {
    fail(`Invalid EXPLAIN (ANALYZE, FORMAT JSON) shape in ${filePath}.`);
  }
  const totals = { rowsRead: 0, rowsFound: 0 };
  collectPaymentsScan(entry.Plan, totals);

  return {
    sql: SQL_BY_MODE[mode],
    rowsRead: Math.round(totals.rowsRead),
    rowsFound: Math.round(totals.rowsFound),
    ms: roundTwo(Number(entry['Execution Time'] ?? 0)),
  };
}

function chooseMiddleRepeat(runs) {
  const ordered = [...runs].sort(
    (a, b) =>
      a.summary.failed - b.summary.failed ||
      a.summary.payP95Ms - b.summary.payP95Ms ||
      a.repeat - b.repeat,
  );
  return ordered[Math.floor(ordered.length / 2)];
}

export function findRecordingProblems({
  runsByMode,
  machine,
  paymentLimitMs = PAYMENT_LIMIT_MS,
}) {
  const problems = [];
  const allRuns = MODES.flatMap((mode) => runsByMode?.[mode] ?? []);
  if (
    allRuns.some(
      (run) =>
        !Number.isFinite(run.summary.productsFailed) ||
        !Number.isFinite(run.summary.ordersRefused),
    )
  ) {
    problems.push('This recording has no status values. Record again.');
  }

  for (const mode of MODES) {
    for (const run of runsByMode?.[mode] ?? []) {
      const label = `${mode}-${run.repeat}`;
      if (run.summary.productsFailed > 0) {
        problems.push(
          `Run ${label} had ${run.summary.productsFailed} failed product page requests (expected 200).`,
        );
      }
      if (run.summary.ordersRefused > 0) {
        problems.push(
          `Run ${label} had ${run.summary.ordersRefused} refused order requests (expected 201).`,
        );
      }
    }
  }

  const busyFixed = (runsByMode?.fixed ?? []).some(
    (run) => run.summary.productsP95Ms >= FIXED_PRODUCTS_P95_LIMIT_MS,
  );
  if (busyFixed) {
    problems.push('The computer was busy during this recording. Record again.');
  }

  const slowRuns = runsByMode?.slow ?? [];
  if (slowRuns.length > 0) {
    const shownSlow = chooseMiddleRepeat(slowRuns);
    const total = shownSlow.customers.length;
    const waitedToLimit = shownSlow.customers.filter(
      (row) => row[2] - row[1] >= paymentLimitMs,
    ).length;
    if (total === 0 || waitedToLimit * 2 < total) {
      problems.push(
        `Shown slow repeat (slow-${shownSlow.repeat}) had only ${waitedToLimit} of ${total} customers wait to the ${paymentLimitMs} ms payment limit.`,
      );
    }
  }

  const safeMachine = machine && typeof machine === 'object' ? machine : {};
  for (const field of REQUIRED_MACHINE_NUMBERS) {
    const value = safeMachine[field];
    if (typeof value !== 'number' || !Number.isFinite(value) || value <= 0) {
      problems.push(`Missing or invalid machine value: ${field}.`);
    }
  }
  if (typeof safeMachine.system !== 'string' || safeMachine.system.trim() === '') {
    problems.push('Missing or invalid machine value: system.');
  }

  return problems;
}

function toPositiveInt(raw) {
  if (raw === null || raw === undefined || raw === '' || typeof raw === 'boolean') {
    return null;
  }
  const value = Number(raw);
  if (!Number.isFinite(value) || value <= 0) {
    return null;
  }
  const rounded = Math.round(value);
  return rounded > 0 ? rounded : null;
}

function readMeta(rawDir) {
  const metaPath = path.join(rawDir, 'meta.json');
  const empty = {
    machine: {
      cpuCores: null,
      cpuThreads: null,
      memoryGb: null,
      system: null,
    },
    k6: 'unknown',
    postgres: '18',
  };
  if (!fs.existsSync(metaPath)) {
    return empty;
  }
  const meta = JSON.parse(fs.readFileSync(metaPath, 'utf8'));
  const rawMachine = meta.machine ?? {};
  const system =
    typeof rawMachine.system === 'string' && rawMachine.system.trim() !== ''
      ? rawMachine.system.trim()
      : null;
  return {
    machine: {
      cpuCores: toPositiveInt(rawMachine.cpuCores),
      cpuThreads: toPositiveInt(rawMachine.cpuThreads),
      memoryGb: toPositiveInt(rawMachine.memoryGb),
      system,
    },
    k6: String(meta.k6 ?? empty.k6).replace(/\+dirty/g, ''),
    postgres: String(meta.postgres ?? empty.postgres),
  };
}

function buildVersion(runs, plan) {
  const shown = chooseMiddleRepeat(runs);
  return {
    shown: shown.repeat,
    paid: shown.summary.paid,
    failed: shown.summary.failed,
    payP50Ms: shown.summary.payP50Ms,
    payP95Ms: shown.summary.payP95Ms,
    payMaxMs: shown.summary.payMaxMs,
    productsP95Ms: shown.summary.productsP95Ms,
    orderP95Ms: shown.summary.orderP95Ms,
    lengthMs: shown.summary.lengthMs,
    repeats: runs.map((run) => {
      const item = {
        paid: run.summary.paid,
        failed: run.summary.failed,
        payP95Ms: run.summary.payP95Ms,
      };
      if (Object.hasOwn(run.summary, 'productsFailed')) {
        item.productsFailed = run.summary.productsFailed;
      }
      if (Object.hasOwn(run.summary, 'ordersRefused')) {
        item.ordersRefused = run.summary.ordersRefused;
      }
      return item;
    }),
    query: plan,
    _shownCustomers: shown.customers,
    _shownRecordedAt: shown.recordedAt,
  };
}

function stripInternal(version) {
  const { _shownCustomers, _shownRecordedAt, ...publicVersion } = version;
  return publicVersion;
}

function main() {
  const args = process.argv.slice(2);
  if (args.length !== 3) {
    fail(
      'Usage: node build-data.mjs <rawDir> <resultsDir> <pageDataDir>',
    );
  }
  const [rawDir, resultsDir, pageDataDir] = args;

  const runsByMode = { slow: [], fixed: [] };

  for (const mode of MODES) {
    for (const repeat of REPEATS) {
      const rawPath = path.join(rawDir, `${mode}-${repeat}.json`);
      runsByMode[mode].push(parseK6Run(rawPath, mode, repeat));
    }
  }

  const meta = readMeta(rawDir);
  const problems = findRecordingProblems({ runsByMode, machine: meta.machine });
  if (problems.length > 0) {
    fail(problems.join('\n'));
  }

  const slowPlan = parsePlan(path.join(rawDir, 'plan-slow.json'), 'slow');
  const fixedPlan = parsePlan(path.join(rawDir, 'plan-fixed.json'), 'fixed');
  const slowVersion = buildVersion(runsByMode.slow, slowPlan);
  const fixedVersion = buildVersion(runsByMode.fixed, fixedPlan);

  fs.mkdirSync(resultsDir, { recursive: true });
  fs.mkdirSync(pageDataDir, { recursive: true });

  for (const mode of MODES) {
    for (const parsed of runsByMode[mode]) {
      const resultPayload = {
        mode: parsed.mode,
        repeat: parsed.repeat,
        recordedAt: parsed.recordedAt,
        customers: parsed.customers,
      };
      fs.writeFileSync(
        path.join(resultsDir, `${mode}-${parsed.repeat}.json`),
        `${JSON.stringify(resultPayload)}\n`,
      );
    }
  }

  const runJson = {
    recordedAt: slowVersion._shownRecordedAt,
    machine: meta.machine,
    settings: {
      customers: EXPECTED_CUSTOMERS,
      arrivalSeconds: 20,
      paymentLimitMs: PAYMENT_LIMIT_MS,
      databaseCores: 2,
      paymentConnections: 10,
      storedPayments: 2000000,
      k6: meta.k6,
      postgres: meta.postgres,
    },
    slow: stripInternal(slowVersion),
    fixed: stripInternal(fixedVersion),
  };

  const crowdJson = {
    slow: slowVersion._shownCustomers.map(([arrive, pay, end, ok]) => [
      arrive,
      pay,
      end,
      ok,
    ]),
    fixed: fixedVersion._shownCustomers.map(([arrive, pay, end, ok]) => [
      arrive,
      pay,
      end,
      ok,
    ]),
  };

  fs.writeFileSync(
    path.join(pageDataDir, 'run.json'),
    `${JSON.stringify(runJson, null, 2)}\n`,
  );
  fs.writeFileSync(
    path.join(pageDataDir, 'crowd.json'),
    `${JSON.stringify(crowdJson)}\n`,
  );
}

const isMainModule =
  Boolean(process.argv[1]) &&
  path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMainModule) {
  main();
}
