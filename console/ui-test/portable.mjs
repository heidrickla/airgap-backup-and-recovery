import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";

const KEY_LENGTH = Buffer.byteLength("AIRGAP-RECOVERY-KEY-1\n") + 32;
let fixture;

export function configurePortable(binary, directory) {
  const source = path.join(directory, "portable-source");
  fs.mkdirSync(path.join(source, "etc/airgap"), {recursive: true});
  fs.writeFileSync(path.join(source, "etc/airgap/site.json"), JSON.stringify({vms:["browser-fixture"]}));
  fixture = {binary, directory, source, staged: path.join(directory, "portable-stage")};
}

export function portableRequest(req, _res, url, send) {
  const fail = (code, error) => send(code, "application/json", JSON.stringify({error}));
  if (!fixture || req.method !== "POST" || req.headers["x-airgap-request"] !== "1"
      || req.headers["content-type"] !== "application/octet-stream") return fail(403, "Portable fixture request refused.");
  const chunks = [];
  req.on("data", chunk => chunks.push(chunk));
  req.on("end", () => {
    const scratch = fs.mkdtempSync(path.join(fixture.directory, "portable-request-"));
    try {
      const bytes = Buffer.concat(chunks);
      fs.writeFileSync(path.join(scratch, "key"), bytes.subarray(0, KEY_LENGTH), {mode: 0o600});
      const archive = bytes.subarray(KEY_LENGTH);
      fs.writeFileSync(path.join(scratch, "archive"), archive, {mode: 0o600});
      const op = url.pathname.split("/")[3];
      const args = [];
      if (op === "export") {
        fs.unlinkSync(path.join(scratch, "archive"));
        args.push(fixture.source);
      } else if (op === "prepare") {
        if (url.pathname.split("/")[4] !== createHash("sha256").update(archive).digest("hex")) {
          return fail(400, "Preview the selected archive again.");
        }
        args.push(fixture.staged);
      } else if (op !== "preview") {
        return fail(404, "Unknown portability fixture operation.");
      }
      const result = spawnSync(fixture.binary, ["portable", op, "archive", "key", ...args], {
        cwd: scratch, encoding: "utf8", timeout: 5000
      });
      if (result.status !== 0) return fail(400, result.stderr?.trim() || "The portable fixture failed.");
      if (op === "export") return send(200, "application/octet-stream", fs.readFileSync(path.join(scratch, "archive")));
      if (op === "prepare") return send(200, "application/json", JSON.stringify({directory: fixture.staged}));
      return send(200, "application/json", result.stdout);
    } finally {
      fs.rmSync(scratch, {recursive: true, force: true});
    }
  });
}

export async function testPortable({check, expect, evaluate, sleep}) {
  if (!fixture) return;
  await check("Software updates retain the schedule and distinguish local and worker status", async () => {
    const result = await evaluate(`(() => {
      go("configuration");
      const d={protection:{admin:true},updates:{installed:true,enrolled:true,revision:"schedule",
          timer:{installed:true,schedule:{days:[6],time:"12:00",zone:"UTC",every_hours:0},active:true,enabled:true},
          status:{state:"rolled-back",message:"Current release preserved.",updated_at:1770000000}},
          infrastructure:{sources:[{label:"Lab worker",status:{fresh:false,updates:{state:"deferred",updated_at:1770000000}}}]}};
      renderUpdates(d);
      const before=$("patch-status").textContent+" "+$("patch-details").textContent;
      $("patch-schedule").click();
      const values=jobReadSchedule();
      $("ir-dialog").close();
      renderUpdates({...d,protection:{admin:false}});
      const refused=$("patch-run").hidden && $("patch-schedule").hidden;
      renderUpdates(D);
      return {before,values,refused,timestamps:before.split(jobDate(1770000000)).length-1};
    })()`);
    expect(result.before.includes("Rolled back") && result.before.includes("Lab worker") && result.before.includes("Last known report"),"local or worker status lost");
    expect(result.timestamps===2,"server and worker timestamps should use the same time zone");
    expect(result.refused && result.values.days.join()==="6" && result.values.time==="12:00" && result.values.zone==="UTC", "incorrect maintenance scope or schedule");
  });
  const until = async expression => {
    for (let i = 0; i < 100; ++i) {
      if (await evaluate(expression)) return;
      await sleep(30);
    }
    throw new Error("The configuration view did not reach the expected state.");
  };
  await check("Configuration exports an encrypted archive, rejects a wrong key, previews and prepares a clean directory", async () => {
    // Intercept the browser save dialog and submit the exact downloaded blobs as files.
    await evaluate(`(() => {
      go("configuration");
      const create = URL.createObjectURL;
      const click = HTMLAnchorElement.prototype.click;
      window.portableDownloaded = Object.create(null);
      const blobs = new Map();
      URL.createObjectURL = function(blob) {
        const url = create.call(this, blob);
        blobs.set(url, blob);
        return url;
      };
      HTMLAnchorElement.prototype.click = function() {
        if (this.download && blobs.has(this.href)) {
          portableDownloaded[this.download] = blobs.get(this.href);
          return;
        }
        return click.call(this);
      };
      window.restorePortableDownloads = () => {
        URL.createObjectURL = create;
        HTMLAnchorElement.prototype.click = click;
        delete window.portableDownloaded;
        delete window.setPortableFile;
        delete window.restorePortableDownloads;
      };
      window.setPortableFile = (control, name, blob) => {
        const data = new DataTransfer();
        data.items.add(new File([blob], name));
        const input = document.getElementById(control);
        input.files = data.files;
        input.dispatchEvent(new Event("change", {bubbles: true}));
      };
      document.getElementById("portable-keygen").click();
      setPortableFile("portable-export-key", "operator.key", portableDownloaded["airgap-recovery.key"]);
      document.getElementById("portable-export").requestSubmit();
    })()`);
    try {
      await until('Object.keys(portableDownloaded).some(name => name.endsWith(".airgap"))');
      await evaluate(`(async () => {
        const archiveName = Object.keys(portableDownloaded).find(name => name.endsWith(".airgap"));
        setPortableFile("portable-archive", archiveName, portableDownloaded[archiveName]);
        const wrong = new Uint8Array(await portableDownloaded["airgap-recovery.key"].arrayBuffer());
        wrong[wrong.length - 1] ^= 1;
        setPortableFile("portable-recovery-key", "wrong.key", wrong);
        document.getElementById("portable-recovery").requestSubmit();
      })()`);
      await until('document.getElementById("portable-recovery-status").textContent.includes("authenticate")');
      expect(await evaluate('document.getElementById("portable-preview").hidden'), "wrong key exposed a preview");
      expect(!fs.existsSync(fixture.staged), "wrong key created a recovery directory");
      await evaluate(`(() => {
        setPortableFile("portable-recovery-key", "operator.key", portableDownloaded["airgap-recovery.key"]);
        document.getElementById("portable-recovery").requestSubmit();
      })()`);
      await until('!document.getElementById("portable-preview").hidden');
      expect(await evaluate('document.activeElement.id === "portable-preview-heading"'), "preview did not receive focus");
      expect(await evaluate('document.getElementById("portable-files").textContent.includes("etc/airgap/site.json")'), "missing recovered site settings");
      expect(!fs.existsSync(fixture.staged), "preview created a recovery directory");
      await evaluate('document.getElementById("portable-prepare").click()');
      await until('document.getElementById("portable-recovery-status").textContent.includes("Recovery files prepared")');
      const site = JSON.parse(fs.readFileSync(path.join(fixture.staged, "etc/airgap/site.json"), "utf8"));
      expect(site.vms[0] === "browser-fixture", "prepared files lost site settings");
      expect(!fs.existsSync(path.join(fixture.staged, "etc/systemd/system/timers.target.wants")), "prepared files enable a timer");
    } finally {
      await evaluate('restorePortableDownloads()');
    }
  });
}
