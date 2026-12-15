#!/usr/bin/env node
// 两个真实版本分别读写合成库。回退只恢复停机备份的副本，绝不覆盖升级后的目录。
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import fs from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const [oldBinary, newBinary] = process.argv.slice(2).map(p => path.resolve(p));
assert.ok(newBinary, "请传入 2.4.1 和新版程序路径");
const root = await fs.mkdtemp(path.join(os.tmpdir(), "pass-history-upgrade-"));
const [live, backup, restored, rollback] = ["live", "backup", "restored", "rollback"].map(name => path.join(root, name));
const hashes = async dir => {
  const result = {};
  for (const name of await fs.readdir(dir, {recursive:true})) {
    const p = path.join(dir,name);
    if (name.endsWith(".lock") || !(await fs.stat(p)).isFile()) continue;
    result[name] = createHash("sha256").update(await fs.readFile(p)).digest("hex");
  }
  return result;
};
async function run(binary, data, check, budget = "") {
  const server = net.createServer().listen(0,"127.0.0.1");
  await once(server,"listening");
  const port = server.address().port;
  await new Promise(resolve => server.close(resolve));
  const base = "http://127.0.0.1:" + port;
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith("PASS_WEB_")));
  const child = spawn(binary, [], {windowsHide:true, cwd:root, stdio:["ignore","ignore","pipe"],
    env:{...env, PASS_WEB_HOST:"127.0.0.1", PASS_WEB_PORT:String(port), PASS_WEB_DATA_DIR:data,
      PASS_WEB_STATIC_DIR:root, PASS_WEB_HISTORY_MAX_BYTES:budget}});
  let log = "";
  child.stderr.on("data", b => {log += b;});
  const closed = once(child,"close");
  try {
    if (!check) {
      // 旧版必须在回收任何文件前拒绝新版索引。
      for(let n=0; n<100 && child.exitCode === null; n++) await delay(50);
      assert.ok(child.exitCode > 0);
      await closed;
      assert.match(log,/历史索引版本不受支持/);
      return;
    }
    let version;
    for(let n=0; n<100; n++) {
      assert.equal(child.exitCode,null,log);
      try {version=(await (await fetch(base+"/healthz")).json()).version; break;} catch {await delay(50);}
    }
    assert.ok(version);
    assert.equal(version === "2.4.1", binary === oldBinary);
    const rpc = async (name,args={}) => {
      const res=await fetch(base+"/api/invoke/"+name, {method:"POST", headers:{"content-type":"application/json"},
        body:JSON.stringify(args),signal:AbortSignal.timeout(15000)});
      const body=await res.json();
      assert.equal(res.status,200,body.error || name);
      return body.result;
    };
    await check(rpc,async () => (await rpc("get_app_state")).activeAccounts[0]?.note);
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed;
  }
}
try {
  let id;
  const input = note => ({sites:["history.invalid"],note});
  const edit = (rpc,note) => rpc("update_account",{id,input:input(note)});
  await run(oldBinary,live,async rpc => {
    id=(await rpc("create_account",{input:input("before")})).recordId;
    await edit(rpc,"old");
  });
  await fs.cp(live,backup,{recursive:true});
  const frozen = await hashes(backup);
  await run(newBinary,live,async (rpc,read) => {
    assert.equal(await read(),"old");
    await edit(rpc,"first");
    await edit(rpc,"second");
  });
  await fs.cp(live,restored,{recursive:true});
  const upgraded = await hashes(live);
  await run(oldBinary,restored,null);
  assert.deepEqual(await hashes(restored),upgraded);
  await run(newBinary,restored,async (rpc,read) => {
    for (const expected of ["first","old","before"]) {
      await rpc("undo_last_operation");
      assert.equal(await read(),expected);
    }
    for (const expected of ["old","first","second"]) {
      await rpc("redo_last_operation");
      assert.equal(await read(),expected);
    }
  });
  await fs.cp(backup,rollback,{recursive:true});
  await run(oldBinary,rollback,async (rpc,read) => {
    assert.equal(await read(),"old");
    await rpc("undo_last_operation");
    assert.equal(await read(),"before");
    await rpc("redo_last_operation");
    assert.equal(await read(),"old");
  });
  await run(newBinary,restored,async rpc => {await edit(rpc,"tiny-budget");},"1");
  assert.equal((await fs.readdir(path.join(restored,"history"))).length,1);
  await run(newBinary,restored,async (rpc,read) => {
    await rpc("undo_last_operation");
    assert.equal(await read(),"second");
  },"1");
  assert.deepEqual(await hashes(backup),frozen);
  assert.deepEqual(await hashes(live),upgraded);
  console.log("PASS_HISTORY_UPGRADE_BACKUP_ROLLBACK_OK");
} finally {
  await fs.rm(root,{recursive:true,force:true});
}
