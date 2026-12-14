// Run the real PowerShell receiver against synthetic Hyper-V cmdlets.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const powerShell = path.resolve(process.argv[2]);
const host = "44f10000-e74b-4c68-95c8-8bc223a123c9";
const vm = "4dd40000-5b70-4cb4-affe-03e4a9bda3ce";
const subject = {instance:host,object:vm,identity:vm,node:null};
const toolRoot = path.join(import.meta.dirname,"..");
const target = path.join(toolRoot,"..","target");
fs.mkdirSync(target,{recursive:true});
const fixture = fs.mkdtempSync(path.join(target,"hyperv-test-"));
const spool = path.join(fixture,"spool");
const copies = path.join(fixture,"copies");
const trace = path.join(fixture,"operations");
for (const p of [spool,copies]) fs.mkdirSync(p);

function invoke(request,{bundle=Buffer.alloc(0),mode="",command="airgap-native",restore=true}={}) {
  fs.writeFileSync(trace,"");
  const args = ["-NoLogo","-NoProfile","-NonInteractive","-File",path.join(toolRoot,"hyperv-native.ps1"),"-Spool",spool];
  if (restore) args.push("-RestoreRoot",copies);
  const result = spawnSync(powerShell,args,{
    input:Buffer.concat([Buffer.from(JSON.stringify(request)+"\n"),bundle]),timeout:12000,maxBuffer:5<<20,
    env:{...process.env,SSH_ORIGINAL_COMMAND:command,PSModulePath:path.join(import.meta.dirname,"fixtures"),
      HYPERV_FIXTURE_MODE:mode,HYPERV_FIXTURE_TRACE:trace,POWERSHELL_TELEMETRY_OPTOUT:"1",
      XDG_CACHE_HOME:fixture,XDG_CONFIG_HOME:fixture}
  });
  assert.equal(result.error,undefined);
  assert.deepEqual(fs.readdirSync(spool).filter(name=>name!==".airgap.lock"),[],"temporary export or restore stage was leaked");
  return {...result,events:fs.readFileSync(trace,"utf8").trim().split("\n").filter(Boolean)};
}

function test(name,fn) {
  fn();
  console.log(`ok - ${name}`);
}

try {
  let bundle;
  test("checks the exact host and VM before accepting a request",()=>{
    const check = invoke({op:"check",subject});
    assert.equal(check.status,0,check.stderr.toString());
    assert.deepEqual(JSON.parse(check.stdout),{status:"ready"});
    const wrong = invoke({op:"capture",subject:{...subject,instance:vm}});
    assert.equal(wrong.status,1);
    assert.deepEqual(wrong.events,[]);
    assert.equal(invoke({op:"check",subject},{command:"powershell"}).status,1);
  });
  test("exports a live guest with config, checkpoint, disk chain and data disk",()=>{
    const capture = invoke({op:"capture",subject});
    assert.equal(capture.status,0,capture.stderr.toString());
    assert.deepEqual(capture.events,["export:production-checkpoint","compare:copy-with-new-id"]);
    bundle = capture.stdout;
    const manifest = JSON.parse(bundle.subarray(0,bundle.indexOf(10)));
    assert.equal(manifest.host,host);
    assert.equal(manifest.vm,vm);
    assert.equal(manifest.files.length,5);
    assert.equal(manifest.disks.length,2);
    for (const mode of ["missing-disk","external-parent"]) {
      const refused = invoke({op:"capture",subject},{mode});
      assert.equal(refused.status,1,mode);
      assert.equal(refused.stdout.length,0,mode);
    }
    if (process.env.AIRGAP_HYPERV_TEST_BUNDLE) fs.writeFileSync(process.env.AIRGAP_HYPERV_TEST_BUNDLE,bundle);
  });
  const operation = () => ({op:"restore",subject,destination:"Recovery",storage:null,bytes:bundle.length});
  test("rejects a corrupt, truncated or wrong-length stream before import",()=>{
    const corrupt = Buffer.from(bundle);
    corrupt[corrupt.indexOf(10)+1] ^= 1;
    for (const invalid of [corrupt,bundle.subarray(0,bundle.length-1)]) {
      const failed = invoke(operation(),{bundle:invalid});
      assert.equal(failed.status,1);
      assert.deepEqual(failed.events,[]);
    }
    const failed = invoke({...operation(),bytes:bundle.length-1},{bundle});
    assert.equal(failed.status,1);
    assert.deepEqual(failed.events,[]);
    assert.deepEqual(fs.readdirSync(copies),[]);
  });
  test("rejects a name collision or disabled restore without creating a copy",()=>{
    const conflict = invoke(operation(),{bundle,mode:"collision"});
    assert.equal(conflict.status,1);
    assert.deepEqual(conflict.events,[]);
    assert.equal(invoke(operation(),{bundle,restore:false}).status,1);
    assert.deepEqual(fs.readdirSync(copies),[]);
  });
  test("disconnects planned adapters before import and verifies a new stopped copy",()=>{
    const restored = invoke(operation(),{bundle});
    assert.equal(restored.status,0,restored.stderr.toString());
    assert.deepEqual(restored.events,["compare:copy-with-new-id","disconnect:planned-adapters","compare:network-isolated","import:isolated-copy","autostart:off","name:copy"]);
    const reply = JSON.parse(restored.stdout);
    assert.match(reply.identity,/^[a-f0-9-]{36}$/);
    assert.notEqual(reply.identity,vm);
    assert.equal(reply.status,"restored");
    const home = fs.readdirSync(copies);
    assert.equal(home.length,1);
    assert.deepEqual(fs.readdirSync(path.join(copies,home[0])).sort(),["Data.vhdx","OS.avhdx"]);
  });
  test("rolls back only the new copy after partial import or failed isolation readback",()=>{
    const keep = fs.readdirSync(copies);
    for (const mode of ["interrupt-import","bad-readback"]) {
      const failed = invoke(operation(),{bundle,mode});
      assert.equal(failed.status,1,mode);
      assert.equal(failed.events.at(-1),"remove:owned-copy",JSON.stringify(failed.events));
      assert.deepEqual(fs.readdirSync(copies),keep,mode);
    }
  });
  test("restores binary data beyond the SSH pipe and copy buffer boundaries",()=>{
    const capture = invoke({op:"capture",subject},{mode:"large-disk"});
    assert.equal(capture.status,0,capture.stderr.toString());
    const payload = capture.stdout;
    const keep = fs.readdirSync(copies);
    const restored = invoke({...operation(),bytes:payload.length},{bundle:payload});
    assert.equal(restored.status,0,restored.stderr.toString());
    const fresh = fs.readdirSync(copies).filter(name=>!keep.includes(name));
    assert.equal(fresh.length,1);
    const disk = fs.readFileSync(path.join(copies,fresh[0],"Data.vhdx"));
    const expected = Buffer.alloc((3<<20)+79);
    expected[0] = 255;
    expected[1<<20] = 26;
    expected[expected.length-1] = 128;
    assert.ok(disk.equals(expected));
  });
  console.log("7 Hyper-V receiver tests passed");
} finally {
  fs.rmSync(fixture,{recursive:true,force:true});
}
