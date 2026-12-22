import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";

import { datedArtifactPath } from "./model-artifact.mjs";
import { writePriceHistoryManifest } from "./write-price-history-manifest.mjs";

const COMMIT_SHA = "a".repeat(40);
const GENERATOR_REVISION = "b".repeat(40);
const CATALOG_REVISION = "c".repeat(40);
const PRICE_CSV = Buffer.from("op,provider,model\n");
const FAMILIES_CSV = Buffer.from(
  "provider,model,canonical_name,family,release_date\n",
);

test("writes checksummed price and family artifacts for one source commit", async (t) => {
  const directory = mkdtempSync(path.join(tmpdir(), "price-history-manifest-"));
  t.after(() => rmSync(directory, { force: true, recursive: true }));
  const csvPath = path.join(directory, `changes.${COMMIT_SHA}.csv`);
  const familiesCsvPath = path.join(
    directory,
    `families.${COMMIT_SHA}.csv`,
  );
  writeFileSync(csvPath, PRICE_CSV);
  writeFileSync(familiesCsvPath, FAMILIES_CSV);

  const result = await writePriceHistoryManifest(
    {
      csv: csvPath,
      families_csv: familiesCsvPath,
      catalog_revision: CATALOG_REVISION,
      generator_revision: GENERATOR_REVISION,
      source_repository: "https://github.com/anomalyco/models.dev",
      source_ref: "dev",
    },
    new Date("2026-07-28T17:00:00-07:00"),
  );

  const expected = {
    schema_version: 2,
    catalog_revision: CATALOG_REVISION,
    generator_revision: GENERATOR_REVISION,
    generated_at: "2026-07-29T00:00:00.000Z",
    source_repository: "https://github.com/anomalyco/models.dev",
    source_ref: "dev",
    source_commit_sha: COMMIT_SHA,
    prices: {
      path: `changes.${sha256(PRICE_CSV)}.csv`,
      dated_path: `changes.2026-07-29.${sha256(PRICE_CSV).slice(0, 12)}.csv`,
      latest_path: "changes.csv",
      bytes: PRICE_CSV.length,
      sha256: sha256(PRICE_CSV),
    },
    families: {
      path: `families.${sha256(FAMILIES_CSV)}.csv`,
      dated_path: `families.2026-07-29.${sha256(FAMILIES_CSV).slice(0, 12)}.csv`,
      latest_path: "families.csv",
      bytes: FAMILIES_CSV.length,
      sha256: sha256(FAMILIES_CSV),
    },
  };
  assert.deepEqual(result.manifest, expected);
  assert.equal(
    readFileSync(result.path, "utf8"),
    `${JSON.stringify(expected, null, 2)}\n`,
  );
  assert.deepEqual(
    readFileSync(path.join(directory, expected.prices.path)),
    PRICE_CSV,
  );
  assert.deepEqual(
    readFileSync(path.join(directory, expected.prices.dated_path)),
    PRICE_CSV,
  );
  assert.deepEqual(
    readFileSync(path.join(directory, expected.prices.latest_path)),
    PRICE_CSV,
  );
  assert.deepEqual(
    readFileSync(path.join(directory, expected.families.path)),
    FAMILIES_CSV,
  );
  assert.deepEqual(
    readFileSync(path.join(directory, expected.families.dated_path)),
    FAMILIES_CSV,
  );
  assert.deepEqual(
    readFileSync(path.join(directory, expected.families.latest_path)),
    FAMILIES_CSV,
  );
  assert.equal(existsSync(csvPath), false);
  assert.equal(existsSync(familiesCsvPath), false);
});

test("keeps a source file whose Git identifier is also its content checksum", async (t) => {
  const directory = mkdtempSync(path.join(tmpdir(), "price-history-manifest-"));
  t.after(() => rmSync(directory, { force: true, recursive: true }));
  const commitSha = sha256(PRICE_CSV);
  const csvPath = path.join(directory, `changes.${commitSha}.csv`);
  const familiesCsvPath = path.join(directory, `families.${commitSha}.csv`);
  writeFileSync(csvPath, PRICE_CSV);
  writeFileSync(familiesCsvPath, FAMILIES_CSV);

  const { manifest } = await writePriceHistoryManifest({
    csv: csvPath,
    families_csv: familiesCsvPath,
    catalog_revision: CATALOG_REVISION,
    generator_revision: GENERATOR_REVISION,
    source_repository: "https://github.com/anomalyco/models.dev",
    source_ref: "dev",
  });

  assert.equal(manifest.prices.path, path.basename(csvPath));
  assert.deepEqual(readFileSync(csvPath), PRICE_CSV);
  assert.deepEqual(readFileSync(path.join(directory, manifest.prices.dated_path)), PRICE_CSV);
  assert.equal(existsSync(familiesCsvPath), false);
});

test("builds dated artifact names from the UTC calendar date", () => {
  assert.equal(
    datedArtifactPath("changes", "2026-07-28T17:00:00-07:00", "abcdef".repeat(10) + "0123"),
    "changes.2026-07-29.abcdefabcdef.csv",
  );
  for (const invalid of ["2026-07-29", "2026-02-30T00:00:00Z", "2026-07-29T24:00:00Z"]) {
    assert.throws(() => datedArtifactPath("changes", invalid, "a".repeat(64)), /generation date is invalid/);
  }
});

test("rejects artifacts generated from different source commits", async (t) => {
  const directory = mkdtempSync(path.join(tmpdir(), "price-history-manifest-"));
  t.after(() => rmSync(directory, { force: true, recursive: true }));
  const csvPath = path.join(directory, `changes.${COMMIT_SHA}.csv`);
  const familiesCsvPath = path.join(
    directory,
    `families.${"c".repeat(40)}.csv`,
  );
  writeFileSync(csvPath, PRICE_CSV);
  writeFileSync(familiesCsvPath, FAMILIES_CSV);

  await assert.rejects(
    writePriceHistoryManifest({
      csv: csvPath,
      families_csv: familiesCsvPath,
      catalog_revision: CATALOG_REVISION,
      generator_revision: GENERATOR_REVISION,
      source_repository: "https://github.com/anomalyco/models.dev",
      source_ref: "dev",
    }),
    /price and family CSVs must use the same source commit/,
  );
});

function sha256(value) {
  return createHash("sha256").update(value).digest("hex");
}
