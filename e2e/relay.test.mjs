import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { after, afterEach, before, beforeEach, test } from "node:test";
import {
  builderUrl,
  createCable,
  createRelay,
  csrfToken,
  insertElement,
  instanceAddress,
  logIn,
  navigatorItem,
  openBrowser,
  openBuilder,
  projectStatus,
  relayOrigin,
  relayPort,
  serverBuild,
  sidebarButton,
  status,
  waitFor,
} from "./helpers.mjs";

const cable = createCable();
const relay = createRelay();
const profiles = mkdtempSync(join(tmpdir(), "webstudio-e2e-profiles-"));
let mine;
let other;

const openState = (options = {}) =>
  new DatabaseSync(
    join(relay.dataDir, "instances", "localhost_3000", "state.db"),
    options
  );

const reopenBrowser = async () => {
  await mine.context.close();
  mine = await openBrowser(join(profiles, "mine"));
};

/** Calls a procedure the way the page would. */
const mutate = async (procedure, input) => {
  const { page } = mine;
  const token = await csrfToken(page.url());
  const [answer] = await page.evaluate(
    async ({ procedure, input, token }) => {
      const response = await fetch(`/trpc/${procedure}?batch=1`, {
        method: "POST",
        headers: { "content-type": "application/json", "x-csrf-token": token },
        body: JSON.stringify({ 0: input }),
      });
      return await response.json();
    },
    { procedure, input, token }
  );
  return answer;
};

const createProject = async (title) => {
  await mine.page.goto(`${relayOrigin}/dashboard`);
  const answer = await mutate("dashboardProject.create", { title });
  return answer.result.data.id;
};

const editElsewhere = async (projectId, tag) => {
  await openBuilder(other.page, projectId, 3000);
  const { version } = serverBuild(projectId);
  await insertElement(other.page, tag);
  await waitFor("the other computer's change", () => serverBuild(projectId).version > version);
  await other.page.goto("about:blank");
};

before(async () => {
  await cable.plug();
  await relay.start();
  [mine, other] = await Promise.all([
    openBrowser(join(profiles, "mine")),
    openBrowser(join(profiles, "other"), { direct: true }),
  ]);
  await mine.page.goto(relayOrigin);
  await mine.page.getByRole("textbox").fill(instanceAddress);
  await mine.page.getByRole("button", { name: "Connect" }).click();
  await mine.page.waitForURL("**/login?*");
  // One at a time: the first login ever creates the account.
  await logIn(mine.page, relayOrigin);
  await logIn(other.page, instanceAddress);
  await mine.page.getByText("My workspace").waitFor();
});

beforeEach(async () => {
  await cable.plug();
  await waitFor("the connection", async () => (await status()).online);
});

afterEach(async (context) => {
  if (context.passed) {
    return;
  }
  mkdirSync("test-results", { recursive: true });
  const path = `test-results/${context.name}.png`;
  await mine.page.screenshot({ path }).catch(() => {});
  console.info(`${mine.page.url()} (see ${path})`);
});

after(async () => {
  await Promise.all([mine?.context.close(), other?.context.close()]);
  await relay.kill();
  await cable.unplug();
  relay.clean();
  rmSync(profiles, { recursive: true, force: true });
});

test("offline work survives a crash and reaches the server", async () => {
  const id = await createProject("Offline work");
  await openBuilder(mine.page, id);
  await insertElement(mine.page, "h1");
  await waitFor("the online save", () => serverBuild(id).tags.includes("h1"));
  const online = serverBuild(id);

  await cable.unplug();
  await insertElement(mine.page, "p");
  await waitFor("the local save", async () => (await projectStatus(id)).pending === 1);

  await relay.kill();
  await relay.start();
  await reopenBrowser();
  await openBuilder(mine.page, id);
  await navigatorItem(mine.page, "h1").waitFor();
  await navigatorItem(mine.page, "p").waitFor();
  await insertElement(mine.page, "blockquote");
  await waitFor("the second local save", async () => (await projectStatus(id)).pending === 2);
  assert.deepEqual(serverBuild(id), online);

  await cable.plug();
  await waitFor("the synchronization", async () => (await projectStatus(id)).pending === 0);
  const synced = serverBuild(id);
  assert.equal(synced.version, online.version + 2);
  assert.ok(synced.tags.includes("p") && synced.tags.includes("blockquote"));

  // The page opened offline keeps working without a reload.
  await insertElement(mine.page, "h1");
  await waitFor("the next save", () => serverBuild(id).version === online.version + 3);
  assert.deepEqual(mine.dialogs, []);
});

test("a panel never opened before works offline", async () => {
  const id = await createProject("Unopened panels");
  await openBuilder(mine.page, id);
  await waitFor("the builder's files", () => {
    const database = openState({ readOnly: true });
    const row = database.prepare("SELECT value FROM meta WHERE key = 'prefetchedManifest'").get();
    database.close();
    return row !== undefined;
  });
  await cable.unplug();
  try {
    await reopenBrowser();
    const failures = [];
    mine.page.on("response", (response) => {
      if (response.status() >= 400 && response.url().includes("/assets/")) {
        failures.push(response.url());
      }
    });
    await openBuilder(mine.page, id);
    for (const name of ["Pages", "Assets", "Components"]) {
      await sidebarButton(mine.page, name).click();
    }
    await mine.page.getByText("Heading", { exact: true }).first().waitFor();
    assert.deepEqual(failures, []);
  } finally {
    await cable.plug();
  }
});

const makeConflict = async (title) => {
  const id = await createProject(title);
  await openBuilder(mine.page, id);
  await cable.unplug();
  await insertElement(mine.page, "h1");
  await waitFor("the local save", async () => (await projectStatus(id)).pending === 1);
  await editElsewhere(id, "blockquote");
  await cable.plug();
  await waitFor("the conflict", async () => (await projectStatus(id)).status === "conflict");
  // Nothing is overwritten before the person has chosen.
  assert.ok(!serverBuild(id).tags.includes("h1"));

  await mine.page.goto(builderUrl(id, relayPort));
  await mine.page.waitForURL("**/_relay/?project=*");
  return id;
};

const readBackup = async (origin) => {
  const { backups } = await status();
  assert.equal(backups[0].origin, origin);
  const response = await fetch(`${relayOrigin}/_relay/api/backups/${backups[0].id}`);
  return (await response.json()).instances.map((instance) => instance.tag);
};

test("a conflict can be settled with the local changes", async () => {
  const id = await makeConflict("Conflict, mine");
  assert.equal((await projectStatus(id)).overlap, 1);
  await mine.page.getByRole("button", { name: "Add my changes" }).click();
  await waitFor("the merge", () => serverBuild(id).tags.includes("h1"));
  assert.ok((await readBackup("server")).includes("blockquote"));
  await openBuilder(mine.page, id);
  await navigatorItem(mine.page, "h1").waitFor();
});

test("a conflict can be settled with the server version", async () => {
  const id = await makeConflict("Conflict, server");
  await mine.page.getByRole("button", { name: "Keep the server version" }).click();
  await waitFor("the choice", async () => (await projectStatus(id)).status === "ok");
  assert.ok((await readBackup("local")).includes("h1"));
  await openBuilder(mine.page, id);
  await navigatorItem(mine.page, "blockquote").waitFor();
  assert.equal(await navigatorItem(mine.page, "h1").count(), 0);
  assert.ok(!serverBuild(id).tags.includes("h1"));
});

test("an expired builder session is renewed without the person", async () => {
  const id = await createProject("Expired session");
  await openBuilder(mine.page, id);
  await cable.unplug();
  await insertElement(mine.page, "h1");
  await waitFor("the local save", async () => (await projectStatus(id)).pending === 1);
  await relay.kill();
  const database = openState();
  database.prepare("DELETE FROM cookie WHERE host LIKE ?").run(`p-${id}%`);
  database.close();
  await relay.start();
  await cable.plug();
  await waitFor("the synchronization", async () => (await projectStatus(id)).pending === 0);
  assert.ok(serverBuild(id).tags.includes("h1"));
});

test("publishing waits for the pending changes", async () => {
  const id = await createProject("Publishing");
  await openBuilder(mine.page, id);
  const settings = {
    projectId: id,
    domains: [],
    destination: "saas",
  };
  await cable.unplug();
  await insertElement(mine.page, "h1");
  await waitFor("the local save", async () => (await projectStatus(id)).pending === 1);
  const refused = await mutate("domain.publish", settings);
  assert.match(refused.error.message, /not reached the server/);

  await cable.plug();
  await waitFor("the connection", async () => (await status()).online);
  // The test instance has no publisher: only the order matters here.
  const answer = await mutate("domain.publish", settings);
  assert.doesNotMatch(JSON.stringify(answer), /not reached the server|offline/);
  assert.equal((await projectStatus(id)).pending, 0);
  assert.ok(serverBuild(id).tags.includes("h1"));
  assert.equal((await projectStatus(id)).canPublish, true);
});

test("other sites cannot act through the relay", async () => {
  const post = (headers) =>
    fetch(`${relayOrigin}/trpc/build.patch?batch=1`, { method: "POST", body: "{}", headers });
  assert.equal((await post({ "sec-fetch-site": "cross-site" })).status, 403);
  assert.equal((await post({})).status, 403);
});
