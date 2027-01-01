import http from 'k6/http';
import { fail, sleep } from 'k6';
import { Trend } from 'k6/metrics';

const BASE = (__ENV.BASE || '').replace(/\/+$/, '');
const MODE = __ENV.MODE || '';
const REQUEST_TIMEOUT = '15s';
const CUSTOMER_COUNT = 1000;
const SEEDED_CUSTOMERS = 100000;

const customer = new Trend('customer', true);

export const options = {
  scenarios: {
    customers: {
      executor: 'per-vu-iterations',
      vus: CUSTOMER_COUNT,
      iterations: 1,
      maxDuration: '90s',
    },
  },
};

export function setup() {
  if (!BASE) {
    fail('BASE is required (pass -e BASE=http://127.0.0.1:4100)');
  }
  if (MODE !== 'slow' && MODE !== 'fixed') {
    fail(`MODE must be "slow" or "fixed", got "${MODE}"`);
  }

  const res = http.get(`${BASE}/mode`, { timeout: REQUEST_TIMEOUT });
  if (res.status !== 200) {
    fail(`GET ${BASE}/mode returned status ${res.status}`);
  }
  let body;
  try {
    body = JSON.parse(res.body);
  } catch (err) {
    fail(`GET ${BASE}/mode returned invalid JSON: ${err}`);
  }
  if (body.query !== MODE) {
    fail(`shop mode mismatch: expected "${MODE}", got "${body.query}"`);
  }

  return { startMs: Date.now() };
}

function customerIdFor(n) {
  // 7919 is coprime to 100,000, so IDs stay spread and identical across runs.
  return ((n * 7919) % SEEDED_CUSTOMERS) + 1;
}

export default function (data) {
  const n = __VU;
  sleep((n * 20) / 1000);

  const arrive = Math.max(0, Math.round(Date.now() - data.startMs));
  const jsonHeaders = { 'Content-Type': 'application/json' };

  const productsRes = http.get(`${BASE}/products`, { timeout: REQUEST_TIMEOUT });
  const productsMs = Math.max(0, Math.round(productsRes.timings.duration));
  const productsStatus = String(productsRes.status);

  let productId = ((n - 1) % 12) + 1;
  if (productsRes.status === 200) {
    try {
      const list = JSON.parse(productsRes.body);
      if (Array.isArray(list) && list.length > 0) {
        productId = list[n % list.length].id;
      }
    } catch (_) {
      // Keep deterministic fallback product id so the customer record is still written.
    }
  }

  const orderRes = http.post(
    `${BASE}/orders`,
    JSON.stringify({ customer_id: customerIdFor(n), product_id: productId }),
    { headers: jsonHeaders, timeout: REQUEST_TIMEOUT },
  );
  const orderMs = Math.max(0, Math.round(orderRes.timings.duration));
  const orderStatus = String(orderRes.status);

  let orderId = null;
  if (orderRes.status === 201) {
    try {
      orderId = JSON.parse(orderRes.body).order_id;
    } catch (_) {
      orderId = null;
    }
  }

  const pay = Math.max(arrive, Math.round(Date.now() - data.startMs));
  let payDuration = 0;
  let ok = '0';

  if (orderId !== null) {
    const payRes = http.post(
      `${BASE}/payments`,
      JSON.stringify({ order_id: orderId }),
      { headers: jsonHeaders, timeout: REQUEST_TIMEOUT },
    );
    payDuration = Math.max(0, payRes.timings.duration);
    ok = payRes.status === 201 ? '1' : '0';
  }

  const end = Math.max(pay, Math.round(Date.now() - data.startMs));

  customer.add(payDuration, {
    n: String(n),
    arrive: String(arrive),
    pay: String(pay),
    end: String(end),
    ok,
    products: String(productsMs),
    order: String(orderMs),
    productsStatus,
    orderStatus,
  });
}
