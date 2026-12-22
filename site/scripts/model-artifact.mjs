export function datedArtifactPath(name, generatedAt, sha256) {
  if (name !== "changes" && name !== "families") {
    throw new Error(`unsupported model data artifact ${name}`);
  }
  if (typeof sha256 !== "string" || !/^[0-9a-f]{64}$/.test(sha256)) {
    throw new Error(`${name} CSV checksum is invalid`);
  }
  if (
    typeof generatedAt !== "string" ||
    !/^\d{4}-\d{2}-\d{2}T(?:[01]\d|2[0-3]):\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/i.test(generatedAt)
  ) {
    throw new Error("manifest generation date is invalid");
  }
  const generated = new Date(generatedAt);
  const localDate = generatedAt.slice(0, 10);
  const calendarDate = new Date(`${localDate}T00:00:00Z`);
  if (
    Number.isNaN(generated.getTime()) ||
    Number.isNaN(calendarDate.getTime()) ||
    calendarDate.toISOString().slice(0, 10) !== localDate
  ) {
    throw new Error("manifest generation date is invalid");
  }
  const date = generated.toISOString().slice(0, 10);
  if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) {
    throw new Error("manifest generation date is invalid");
  }
  return `${name}.${date}.${sha256.slice(0, 12)}.csv`;
}
