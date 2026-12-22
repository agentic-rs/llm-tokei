import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";

import { restorePriceHistoryBase } from "./restore-price-history-base.mjs";

const COMMIT_SHA = "a".repeat(40);
const GENERATOR_REVISION = "b".repeat(40);
const CSV = Buffer.from(
  "op,ts,commit_sha,sequence,provider,model,input,output,reasoning,cache_read,cache_write,input_audio,output_audio\n",
);

test("restores a compatible deployed change stream", async (t) => {
  const outputDirectory = createOutputDirectory(t);
  const manifest = createManifest();
  const result = await restorePriceHistoryBase(
    createOptions(outputDirectory),
    createFetch(manifest, CSV),
  );

  assert.equal(result.available, true);
  assert.equal(result.base_commit_sha, COMMIT_SHA);
  assert.deepEqual(readFileSync(result.base_csv_path), CSV);
});

test("restores both a dated alias and a dated primary path", async (t) => {
  const outputDirectory = createOutputDirectory(t);
  for (const field of ["dated_path", "path"]) {
    const manifest = createManifest();
    // The artifact date follows UTC when the manifest uses an offset.
    manifest.generated_at = "2026-07-27T20:00:00-04:00";
    const filename = `changes.2026-07-28.${manifest.prices.sha256.slice(0, 12)}.csv`;
    manifest.prices[field] = filename;
    const fetchResponse = createFetch(manifest, CSV);
    const urls = [];
    const result = await restorePriceHistoryBase(createOptions(outputDirectory), async (url) => {
      urls.push(url.pathname);
      return fetchResponse(url);
    });

    assert.equal(result.available, true, result.reason);
    assert.equal(path.basename(result.base_csv_path), filename);
    assert.deepEqual(readFileSync(result.base_csv_path), CSV);
    assert.equal(path.basename(urls[1]), filename);
  }
});

test("rejects invalid dated artifact names before requesting CSV", async (t) => {
  const outputDirectory = createOutputDirectory(t);
  const manifest = createManifest();
  for (const filename of [
    `changes.2026-07-27.${manifest.prices.sha256.slice(0, 12)}.csv`,
    `changes.2026-07-28.${"0".repeat(12)}.csv`,
    `https://example.com/changes.2026-07-28.${manifest.prices.sha256.slice(0, 12)}.csv`,
    null,
  ]) {
    manifest.prices.dated_path = filename;
    const result = await restorePriceHistoryBase(createOptions(outputDirectory), async (url) => {
      assert.match(url.pathname, /\/manifest\.json$/);
      return new Response(JSON.stringify(manifest));
    });
    assert.deepEqual(result, {
      available: false,
      reason: "manifest CSV dated path does not match its date and checksum",
    });
  }
});

test("allows an active CSV transfer to run longer than its inactivity timeout", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const download = await startCsvStream(t);

  t.mock.timers.tick(20_000);
  download.body.enqueue(CSV.subarray(0, 20));
  await new Promise(setImmediate);
  t.mock.timers.tick(20_000);
  download.body.enqueue(CSV.subarray(20));
  download.body.close();

  const result = await download.result;
  assert.equal(result.available, true, result.reason);
  assert.deepEqual(readFileSync(result.base_csv_path), CSV);
  t.mock.timers.tick(30_000);
  assert.equal(download.signal.aborted, false);
});

test("aborts a stalled CSV after the most recent data", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const download = await startCsvStream(t);

  t.mock.timers.tick(20_000);
  download.body.enqueue(CSV.subarray(0, 20));
  await new Promise(setImmediate);
  t.mock.timers.tick(29_999);
  assert.equal(download.signal.aborted, false);
  t.mock.timers.tick(1);

  assert.deepEqual(await download.result, {
    available: false,
    reason: "CSV request stalled for 30 seconds",
  });
});

test("aborts while waiting for a stalled manifest response", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const result = restorePriceHistoryBase(createOptions(createOutputDirectory(t)), (_url, { signal }) => {
    return new Promise((_resolve, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    });
  });
  t.mock.timers.tick(15_000);
  assert.deepEqual(await result, {
    available: false,
    reason: "manifest request stalled for 15 seconds",
  });
});

test("rejects oversized decoded CSV even when the encoded length appears valid", async (t) => {
  const manifest = createManifest();
  const result = await restorePriceHistoryBase(createOptions(createOutputDirectory(t)), async (url) => {
    if (url.pathname.endsWith("/manifest.json")) return new Response(JSON.stringify(manifest));
    // A mocked fetch returns the decoded stream and retains the wire headers.
    return new Response(Buffer.concat([CSV, Buffer.from("x")]), {
      headers: { "content-length": "8", "content-encoding": "gzip" },
    });
  });

  assert.deepEqual(result, {
    available: false,
    reason: `CSV exceeds the ${CSV.length}-byte limit`,
  });
});

test("rejects an incompatible generator revision", async (t) => {
  const outputDirectory = createOutputDirectory(t);
  const manifest = {
    ...createManifest(),
    generator_revision: "c".repeat(40),
  };
  const result = await restorePriceHistoryBase(
    createOptions(outputDirectory),
    createFetch(manifest, CSV),
  );

  assert.deepEqual(result, {
    available: false,
    reason: "generator revision changed",
  });
});

test("rejects a change stream with the wrong checksum", async (t) => {
  const outputDirectory = createOutputDirectory(t);
  const manifest = {
    ...createManifest(),
    prices: {
      ...createManifest().prices,
      path: `changes.${"d".repeat(64)}.csv`,
      sha256: "d".repeat(64),
    },
  };
  const result = await restorePriceHistoryBase(
    createOptions(outputDirectory),
    createFetch(manifest, CSV),
  );

  assert.deepEqual(result, {
    available: false,
    reason: "CSV checksum mismatch",
  });
});

function createOutputDirectory(t) {
  const directory = mkdtempSync(path.join(tmpdir(), "price-history-base-"));
  t.after(() => rmSync(directory, { force: true, recursive: true }));
  return directory;
}

async function startCsvStream(t) {
  let startDownload;
  const started = new Promise((resolve) => {
    startDownload = resolve;
  });
  const result = restorePriceHistoryBase(createOptions(createOutputDirectory(t)), async (url, { signal }) => {
    if (url.pathname.endsWith("/manifest.json")) return new Response(JSON.stringify(createManifest()));
    return new Response(new ReadableStream({
      start(body) {
        signal.addEventListener("abort", () => body.error(signal.reason), { once: true });
        startDownload({ body, signal });
      },
    }));
  });
  const download = await started;
  await new Promise(setImmediate);
  return { ...download, result };
}

function createManifest() {
  return {
    schema_version: 2,
    catalog_revision: "c".repeat(40),
    generator_revision: GENERATOR_REVISION,
    generated_at: "2026-07-28T00:00:00.000Z",
    source_repository: "https://github.com/anomalyco/models.dev",
    source_ref: "dev",
    source_commit_sha: COMMIT_SHA,
    prices: {
      path: `changes.${createHash("sha256").update(CSV).digest("hex")}.csv`,
      latest_path: "changes.csv",
      bytes: CSV.length,
      sha256: createHash("sha256").update(CSV).digest("hex"),
    },
    families: {
      path: `families.${createHash("sha256").update("").digest("hex")}.csv`,
      latest_path: "families.csv",
      bytes: 0,
      sha256: createHash("sha256").update("").digest("hex"),
    },
  };
}

function createOptions(outputDirectory) {
  return {
    generator_revision: GENERATOR_REVISION,
    manifest_url:
      "https://agentic.tokn-ai.dev/llm-tokei/models/manifest.json",
    output_directory: outputDirectory,
    source_ref: "dev",
    source_repository: "https://github.com/anomalyco/models.dev",
  };
}

function createFetch(manifest, csv) {
  return async (url) => {
    if (url.pathname.endsWith("/manifest.json")) {
      return new Response(JSON.stringify(manifest), {
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(csv, {
      headers: { "content-length": String(csv.length) },
    });
  };
}
