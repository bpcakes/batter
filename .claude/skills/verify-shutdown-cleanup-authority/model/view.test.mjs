import assert from "node:assert/strict";
import test from "node:test";
import { step } from "./view.mjs";

test("a failed support read clearing two candidates leaves the runtime unnamed", () => {
  assert.equal(
    step("SupportCheckReads", { toSnap: ["a", "b"] }, { toSnap: [] }),
    "the supervisor reads the settlement of a runtime",
  );
});

test("one removed candidate identifies the runtime for support and freeze reads", () => {
  const before = { toSnap: ["a", "b"] };
  const after = { toSnap: ["a"] };
  assert.equal(step("SupportCheckReads", before, after), "the supervisor reads the settlement of b");
  assert.equal(step("FreezeCaptures", before, after), "the supervisor captures the outcome of b");
});
