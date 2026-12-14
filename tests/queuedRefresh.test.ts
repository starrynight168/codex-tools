import assert from "node:assert/strict";
import test from "node:test";
import { createQueuedRefresh } from "../src/utils/queuedRefresh.ts";

test("queues one fresh read after an import while a read is in flight", async () => {
  const refresh = createQueuedRefresh();
  const calls: string[] = [];
  let release!: () => void;
  const blocked = new Promise<void>((resolve) => { release = resolve; });
  let visible = "";
  const first = refresh(async () => {
    calls.push("old");
    await blocked;
    visible = "before import";
  });
  await Promise.resolve();
  const skipped = refresh(async () => { calls.push("unexpected"); });
  const queued = refresh(async () => {
    calls.push("new");
    visible = "after import";
  }, true);
  refresh(async () => {
    calls.push("new");
    visible = "after import";
  }, true);
  release();
  await Promise.all([first, skipped, queued]);
  assert.deepEqual(calls, ["old", "new"]);
  assert.equal(visible, "after import");
});

test("a queued refresh still runs if the in-flight read fails", async () => {
  const refresh = createQueuedRefresh();
  let release!: () => void;
  const blocked = new Promise<void>((resolve) => { release = resolve; });
  let refreshed = false;
  const first = refresh(async () => {
    await blocked;
    throw new Error("read failed");
  });
  await Promise.resolve();
  const queued = refresh(async () => { refreshed = true; }, true);
  release();
  await Promise.all([first, queued]);
  assert.equal(refreshed, true);
  await refresh(async () => { refreshed = false; });
  assert.equal(refreshed, false);
});
