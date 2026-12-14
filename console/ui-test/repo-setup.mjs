const INSPECT = "20261214T130000-aaaaaa";
const PREPARE = "20261214T130100-bbbbbb";
const DECISION = "20261214T130200-cccccc";
const workspaceReview = "a".repeat(64);
const requestDigest = "b".repeat(64);

export function repositoryFixture() {
  let pending;
  let independent = false;
  let state = "pending";
  return {
    action(action) {
      if (action.kind === "repository-setup" && !action.prepare) return INSPECT;
      if (action.kind === "repository-setup" && action.review === workspaceReview) {
        pending = action;
        return PREPARE;
      }
      if (action.kind === "approval-decision" && independent && action.request === PREPARE && action.digest === requestDigest) {
        state = action.decision === "approve" ? "approved" : "rejected";
        return DECISION;
      }
    },
    result(id) {
      if (id === INSPECT) return {
        id, state:"ok", message:"Read-only repository checks completed.",
        repository_setup:{
          workspace:"/fixture/airgap-repository-setup", destination:"/fixture/airgap-repository-setup/repository",
          uid:1500, gid:1500, private_workspace:true, writable:true, read_only_mount:false,
          nosuid:true,nodev:true,noexec:false,free_bytes:123456789,capacity_bytes:456789012,
          separate_key_ready:true,review:workspaceReview
        }
      };
      if (id === PREPARE) return {id,state:"pending-approval",message:"Awaiting a different administrator in Configuration > Approvals."};
      if (id === DECISION) return {id,state:"ok",message:state === "approved" ? "Isolated repository prepared and verified." : "Request rejected."};
    },
    queue() {
      return {
        policy:{require:["repository"],window_minutes:30},
        records:pending ? [{
          id:PREPARE, digest:requestDigest, status:state, action:pending, summary:"Prepare isolated repository on local",
          requested_by:"Fixture requester", expires_at:1800000000, can_approve:independent && state === "pending",
          can_reject:state === "pending", decided_by:state === "pending" ? null : "Fixture approver",
          decided_at:1800000000, receipt:state === "pending" ? null : DECISION
        }] : []
      };
    },
    independent() { independent = true; }
  };
}

export async function testRepositorySetup({check, expect, evaluate, sleep, posted}, serve, fixture) {
  const until = async expression => {
    for (let n=0; n<100; ++n) {
      if (await evaluate(expression)) return;
      await sleep(40);
    }
    throw new Error("Repository workflow did not reach the expected state.");
  };
  await check("Repository setup reviews read-only evidence, queues a staged repository and gives approval to an independent administrator", async () => {
    const dispose = serve(doc => {
      doc.destinations.network = {
        targets:[{id:"local",label:"Fixture mount",available:false}],
        setup_targets:[{id:"local",label:"Fixture mount",writable:true}]
      };
    });
    const before = posted.length;
    try {
      await evaluate('go("configuration"); load()');
      await until('[...document.getElementById("repo-setup-target").options].some(option => option.value === "local")');
      await evaluate('document.getElementById("repo-setup-target").value = "local"; document.getElementById("repo-setup-form").requestSubmit()');
      await until('!document.getElementById("repo-setup-report").hidden');
      expect(await evaluate('document.getElementById("repo-setup-facts").textContent.includes("Local permissions and encryption do not prevent writer-side deletion")'), "missing immutability qualification");
      expect(posted.length === before + 1 && posted.at(-1).prepare === false, "inspection submitted a write");
      await evaluate('document.getElementById("repo-setup-prepare").click()');
      expect(await evaluate('document.getElementById("dlg").open'), "preparation opened no review");
      await evaluate('document.getElementById("dlg-ok").click()');
      await until('document.getElementById("approval-requests").textContent.includes("Awaiting approval")');
      expect(posted.at(-1).review === workspaceReview, "setup lost the reviewed workspace digest");
      expect(await evaluate('![...document.querySelectorAll("#approval-requests button")].some(button => button.textContent === "Approve")'), "the requester could self-approve");
      fixture.independent();
      await evaluate('document.getElementById("approval-refresh").click()');
      await until('[...document.querySelectorAll("#approval-requests button")].some(button => button.textContent === "Approve")');
      await evaluate(`(() => {
        document.querySelector("#approval-requests details").open = true;
        [...document.querySelectorAll("#approval-requests button")].find(button => button.textContent === "Approve").click();
      })()`);
      expect(await evaluate('document.getElementById("dlg-b").textContent.includes("this exact operation")'), "approval omitted the operation review");
      await evaluate('document.getElementById("dlg-ok").click()');
      await until('document.getElementById("approval-status").textContent.includes("prepared and verified")');
      expect(posted.at(-1).request === PREPARE && posted.at(-1).digest === requestDigest, "approval was not bound to the reviewed action");
      await until('document.getElementById("approval-requests").textContent.includes("Approval recorded")');
    } finally {
      dispose();
    }
  });
}
