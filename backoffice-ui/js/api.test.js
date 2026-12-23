import test from "node:test";
import assert from "node:assert/strict";

globalThis.location = new URL("https://backoffice.example.com/");
globalThis.localStorage = {
  getItem: () => null,
  setItem: () => {},
  removeItem: () => {},
};

const { api, apiBase, ApiError, configure, setApiBase } = await import("./api.js");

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

test("same-origin GET sends same-origin credentials for proxy cookies", async () => {
  setApiBase("");
  const mock = mockFetch(() => jsonResponse({ pairs: [], builders: [] }));
  try {
    const res = await api.pairs();
    assert.deepEqual(res, { pairs: [], builders: [] });
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, "/api/pairs");
    assert.equal(mock.calls[0].init.method, "GET");
    assert.equal(mock.calls[0].init.cache, "no-store");
    assert.equal(mock.calls[0].init.credentials, "same-origin");
  } finally {
    mock.restore();
  }
});

test("same-origin POST sends same-origin credentials and JSON content type", async () => {
  setApiBase("");
  const mock = mockFetch(() => jsonResponse({ status: "applied" }));
  try {
    await api.halt("UPDATER_KEY_WETH_USDC");
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, "/api/pairs/UPDATER_KEY_WETH_USDC/halt");
    assert.equal(mock.calls[0].init.method, "POST");
    assert.equal(mock.calls[0].init.credentials, "same-origin");
    assert.equal(mock.calls[0].init.headers["Content-Type"], "application/json");
  } finally {
    mock.restore();
  }
});

test("cross-origin requests never use credentials include", async () => {
  setApiBase("https://pusher.other.example:8088");
  const mock = mockFetch(() => jsonResponse({ pairs: [] }));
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

test("configure fetches config.json with same-origin credentials and applies api", async () => {
  const mock = mockFetch(() => jsonResponse({ api: "https://api.example.com:8088" }));
  try {
    await configure();
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, "config.json");
    assert.equal(mock.calls[0].init.cache, "no-store");
    assert.equal(mock.calls[0].init.credentials, "same-origin");
    assert.equal(apiBase(), "https://api.example.com:8088");
  } finally {
    setApiBase("");
    mock.restore();
  }
});

test("network failure surfaces ApiError status 0", async () => {
  setApiBase("");
  const mock = mockFetch(() => {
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
    mock.restore();
  }
});
