import test from "node:test";
import assert from "node:assert/strict";

const store = new Map();
globalThis.location = new URL("https://backoffice.example.com/");
globalThis.localStorage = {
  getItem: (k) => (store.has(k) ? store.get(k) : null),
  setItem: (k, v) => store.set(k, String(v)),
  removeItem: (k) => store.delete(k),
};

const { api, apiBase, ApiError, configure, setApiBase } = await import("./api.js");
const auth = await import("./auth.js");

function mockFetch(handler) {
  const calls = [];
  const prev = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    calls.push({ url, init });
    return handler(url, init);
  };
  return {
    calls,
    restore() {
      globalThis.fetch = prev;
    },
  };
}

function jsonResponse(body, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    statusText: status === 200 ? "OK" : "Error",
    json: async () => body,
    text: async () => JSON.stringify(body),
  };
}

test("same-origin GET /api/pairs sends same-origin credentials and returns array", async () => {
  setApiBase("");
  const payload = [{ pair: { key_env: "UPDATER_KEY_WETH_USDC" }, status: "live", pricing: "fixed" }];
  const mock = mockFetch(() => jsonResponse(payload));
  try {
    const res = await api.pairs();
    assert.deepEqual(res, payload);
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, "/api/pairs");
    assert.equal(mock.calls[0].init.method, "GET");
    assert.equal(mock.calls[0].init.cache, "no-store");
    assert.equal(mock.calls[0].init.credentials, "same-origin");
  } finally {
    mock.restore();
  }
});

test("same-origin GET /api/auth sends same-origin credentials and does not loop on 401", async () => {
  setApiBase("");
  const mock = mockFetch(() => jsonResponse({ error: "unauthorized" }, 401));
  try {
    await auth.start(api.auth);
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, "/api/auth");
    assert.equal(mock.calls[0].init.credentials, "same-origin");
  } finally {
    mock.restore();
  }
});

test("same-origin POST sends same-origin credentials, JSON header, and preserves response", async () => {
  setApiBase("");
  const payload = { status: "partial", message: "one pair kept previous config" };
  const mock = mockFetch(() => jsonResponse(payload));
  try {
    const res = await api.halt("UPDATER_KEY_WETH_USDC");
    assert.deepEqual(res, payload);
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, "/api/pairs/UPDATER_KEY_WETH_USDC/halt");
    assert.equal(mock.calls[0].init.method, "POST");
    assert.equal(mock.calls[0].init.credentials, "same-origin");
    assert.equal(mock.calls[0].init.headers["Content-Type"], "application/json");
  } finally {
    mock.restore();
  }
});

test("cross-origin requests use credentials same-origin rather than include", async () => {
  setApiBase("https://pusher.other.example:8088");
  const mock = mockFetch(() => jsonResponse([]));
  try {
    await api.pairs();
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, "https://pusher.other.example:8088/api/pairs");
    assert.equal(mock.calls[0].init.credentials, "same-origin");
  } finally {
    setApiBase("");
    mock.restore();
  }
});

test("configure fetches config.json with same-origin credentials and respects saved override", async () => {
  store.clear();
  const mock = mockFetch(() => jsonResponse({ api: "https://api.example.com:8088" }));
  try {
    await configure();
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, "config.json");
    assert.equal(mock.calls[0].init.cache, "no-store");
    assert.equal(mock.calls[0].init.credentials, "same-origin");
    assert.equal(apiBase(), "https://api.example.com:8088");

    store.set("backoffice-api", "https://saved.example.com:8088");
    await configure();
    assert.equal(apiBase(), "https://saved.example.com:8088");
  } finally {
    store.clear();
    setApiBase("");
    mock.restore();
  }
});

test("network failure surfaces ApiError status 0 while HTTP refusal keeps status", async () => {
  setApiBase("");
  const netMock = mockFetch(() => {
    throw new TypeError("Failed to fetch");
  });
  try {
    await assert.rejects(
      () => api.pairs(),
      (err) =>
        err instanceof ApiError &&
        err.status === 0 &&
        err.message.includes("https://backoffice.example.com"),
    );
  } finally {
    netMock.restore();
  }

  const httpMock = mockFetch(() => jsonResponse({ error: "host refused" }, 403));
  try {
    await assert.rejects(
      () => api.pairs(),
      (err) =>
        err instanceof ApiError && err.status === 403 && err.message === "host refused",
    );
  } finally {
    httpMock.restore();
  }
});
