import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const script = readFileSync(new URL("../assets/directory-recovery.js", import.meta.url), "utf8");

function fixture(fetch) {
  const form = { addEventListener: (event, callback) => { if (event === "submit") form.submit = callback; } };
  const field = { value: "fixture-plan" };
  const status = {};
  const targets = { hidden: true, children: [], replaceChildren() { this.children = []; }, append(node) { this.children.push(node); } };
  const ids = { "directory-recovery-form": form, "directory-plan": field, "directory-recovery-status": status, "directory-recovery-targets": targets };
  const document = { getElementById: id => ids[id], createElement: () => ({}) };
  vm.runInNewContext(script, { document, fetch, encodeURIComponent });
  return { field, status, targets, submit: () => form.submit({ preventDefault() {} }) };
}

const plan = { forest: { dns_name: "forest.test" }, targets: [{ computer_name: "<fixture>", domain: "forest.test", hardware: "virtual", method: { kind: "replica", source: "old.forest.test" } }] };

test("only reviewed replication evidence is presented as verified", async () => {
  let reviewed = null;
  const ui = fixture(async (url, options) => {
    assert.equal(url, "/api/directory-recovery/fixture-plan");
    assert.equal(options.credentials, "same-origin");
    return { ok: true, json: async () => ({ preview: { plan }, review: reviewed }) };
  });
  await ui.submit();
  assert.match(ui.status.textContent, /Awaiting replication evidence/);
  assert.equal(ui.targets.children[0].textContent, "<fixture> in forest.test (virtual). Promote from old.forest.test.");
  reviewed = { verified_domains: ["forest.test"] };
  await ui.submit();
  assert.match(ui.status.textContent, /Replication verified in the isolated network for forest.test/);
  reviewed.retired_controllers = [{controller:"former.forest.test", controller_guid:"old-guid"}];
  await ui.submit();
  assert.match(ui.targets.children[1].textContent, /former\.forest\.test \(old-guid\)/);
  reviewed.verified_domains = [];
  await ui.submit();
  assert.match(ui.status.textContent, /Awaiting replication evidence/);
  assert.equal(ui.targets.children.length, 1);
});

test("a late plan response cannot overwrite a newer refusal", async () => {
  let resolveFirst;
  const ui = fixture(async url => {
    if (url.endsWith("fixture-plan")) return new Promise(resolve => { resolveFirst = resolve; });
    return { ok: false, json: async () => ({ error: "No current signed plan" }) };
  });
  const first = ui.submit();
  ui.field.value = "missing";
  await ui.submit();
  resolveFirst({ ok: true, json: async () => ({ preview: { plan }, review: null }) });
  await first;
  assert.equal(ui.status.textContent, "No current signed plan");
  assert.equal(ui.targets.hidden, true);
});
