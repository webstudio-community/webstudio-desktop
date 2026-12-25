import { execFileSync, spawn } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { createRequire } from "node:module";
import http from "node:http";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

// `require` also finds a globally installed Playwright.
const { chromium } = createRequire(import.meta.url)("playwright");

const root = fileURLToPath(new URL("..", import.meta.url));
const relayBinary =
  process.env.RELAY_BINARY ?? join(root, "target/debug/webstudio-relay");
const composeFile = join(root, "e2e/instance/compose.yaml");
// The instance also calls itself at its public address, so the relay must use
// the port the instance knows.
const instancePort = 3001;
const cablePort = 3000;

export const relayPort = 47900;
export const relayOrigin = `http://localhost:${relayPort}`;
export const instanceAddress = `http://localhost:${cablePort}`;
export const credentials = { email: "e2e@example.com", password: "e2e-secret" };

export const waitFor = async (what, check, timeout = 15_000) => {
  const deadline = Date.now() + timeout;
  let last;
  while (Date.now() < deadline) {
    last = await check();
    if (last) {
      return last;
    }
    await sleep(200);
  }
  throw new Error(`Timed out waiting for ${what}`);
};

/** The network cable between the relay and the instance. */
export const createCable = () => {
  let server;
  const sockets = new Set();
  return {
    plug: () =>
      new Promise((resolve) => {
        if (server?.listening) {
          resolve();
          return;
        }
        server = net.createServer((client) => {
          const upstream = net.connect(instancePort, "127.0.0.1");
          for (const socket of [client, upstream]) {
            sockets.add(socket);
            socket.on("close", () => sockets.delete(socket));
            socket.on("error", () => {
              client.destroy();
              upstream.destroy();
            });
          }
          client.pipe(upstream).pipe(client);
        });
        server.listen(cablePort, "127.0.0.1", resolve);
      }),
    unplug: () =>
      new Promise((resolve) => {
        server.close(resolve);
        for (const socket of sockets) {
          socket.destroy();
        }
      }),
  };
};

export const createRelay = () => {
  const dataDir = mkdtempSync(join(tmpdir(), "webstudio-relay-e2e-"));
  let child;
  process.on("exit", () => child?.kill("SIGKILL"));
  // An interrupted run must not leave a relay holding the port.
  for (const signal of ["SIGINT", "SIGTERM"]) {
    process.on(signal, () => process.exit(1));
  }
  return {
    dataDir,
    start: async () => {
      child = spawn(
        relayBinary,
        ["--data-dir", dataDir, "--port", String(relayPort)],
        { stdio: ["ignore", "inherit", "inherit"] }
      );
      await waitFor("the relay", () => {
        if (child.exitCode !== null) {
          throw new Error("The relay did not start: is its port in use?");
        }
        return status().catch(() => false);
      });
    },
    // SIGKILL: what is saved must survive a crash, not only a clean exit.
    kill: () =>
      new Promise((resolve) => {
        if (child.exitCode !== null || child.signalCode !== null) {
          resolve();
          return;
        }
        child.once("exit", resolve);
        child.kill("SIGKILL");
      }),
    clean: () => rmSync(dataDir, { recursive: true, force: true }),
  };
};

export const status = async () => {
  const response = await fetch(`${relayOrigin}/_relay/api/status`);
  return await response.json();
};

export const projectStatus = async (id) =>
  (await status()).projects.find((project) => project.id === id);

/** The page hides its token once started: read it from the raw document. */
export const csrfToken = async (url) => {
  const { host, pathname, search } = new URL(url);
  // Node does not resolve `*.localhost` everywhere, unlike browsers.
  const html = await new Promise((resolve, reject) => {
    http
      .get(
        {
          host: "127.0.0.1",
          port: relayPort,
          path: pathname + search,
          headers: {
            host,
            "sec-fetch-mode": "navigate",
            "sec-fetch-dest": "document",
          },
        },
        (response) => {
          response.setEncoding("utf8");
          response.toArray().then((chunks) => resolve(chunks.join("")), reject);
        }
      )
      .on("error", reject);
  });
  return html.match(/csrfToken":"([^"]+)/)[1];
};

export const sql = (query) =>
  execFileSync(
    "docker",
    ["compose", "-f", composeFile, "exec", "-T", "db"].concat(
      ["psql", "-U", "postgres", "webstudio", "-tAc", query]
    ),
    { encoding: "utf8" }
  ).trim();

/** The project as stored by the instance. */
export const serverBuild = (projectId) => {
  const [version, instances] = sql(
    `select version, instances from "Build" where "projectId" = '${projectId}' and deployment is null`
  ).split("|");
  return {
    version: Number(version),
    tags: JSON.parse(instances).map((instance) => instance.tag),
  };
};

/** `direct` reaches the instance even when the cable is unplugged. */
export const openBrowser = async (profile, { direct = false } = {}) => {
  const context = await chromium.launchPersistentContext(profile, {
    viewport: { width: 1400, height: 900 },
    locale: "en-US",
    args: direct
      ? [`--host-resolver-rules=MAP * 127.0.0.1:${instancePort}`]
      : [],
  });
  context.setDefaultTimeout(8_000);
  const page = context.pages()[0];
  const dialogs = [];
  page.on("dialog", async (dialog) => {
    dialogs.push(dialog.message());
    await dialog.accept();
  });
  return { context, page, dialogs };
};

export const logIn = async (page, origin) => {
  await page.goto(`${origin}/dashboard`);
  await page.fill('input[name="email"]', credentials.email);
  await page.fill('input[name="password"]', credentials.password);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
  await page.waitForURL("**/dashboard");
};

export const builderUrl = (projectId, port) =>
  `http://p-${projectId}.localhost:${port}/`;

export const openBuilder = async (page, projectId, port = relayPort) => {
  await page.goto(builderUrl(projectId, port));
  await navigatorItem(page, "body").waitFor();
};

export const navigatorItem = (page, tag) =>
  page
    .locator("button[data-navigator-instance-id]")
    .filter({ hasText: `<${tag}>` })
    .first();

export const sidebarButton = (page, name) =>
  page.locator(`button[aria-label="${name}"]`).first();

const componentLabels = { h1: "Heading", p: "Paragraph", blockquote: "Blockquote" };

export const insertElement = async (page, tag) => {
  await navigatorItem(page, "body").click();
  await sidebarButton(page, "Components").click();
  await page.getByText(componentLabels[tag], { exact: true }).first().click();
  await navigatorItem(page, tag).waitFor();
};
