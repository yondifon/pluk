import { describe, expect, test } from "bun:test";
import type { SignIn } from "./proxy-tools";
import { mountServerTools } from "./server-tools";
import type { Integration } from "./types";

type Row = ReturnType<typeof tool>;

/**
 * Stands in for the host: records what the panel asked it to do, and answers
 * the enable route the way the adapter does, so a ticked tool comes back
 * approved.
 */
function host(auth: SignIn, tools: Row[]) {
  const calls: Array<Record<string, unknown>> = [];
  const state = { auth, tools, keepChangedToolsEnabled: false };
  Object.assign(window, {
    __TAURI__: {
      core: {
        invoke: async (cmd: string, args: Record<string, unknown>) => {
          calls.push({ cmd, ...args });
          if (cmd !== "integration_api") return null;
          const subpath = String(args.subpath);
          if (subpath.includes("auth")) return { status: 200, body: { auth: state.auth } };
          if (subpath.endsWith("/proxy/keep-enabled")) {
            state.keepChangedToolsEnabled = JSON.parse(String(args.body)).enabled;
          }
          if (subpath.endsWith("/proxy/enable")) {
            const body = JSON.parse(String(args.body)) as { names: string[]; enabled: boolean };
            state.tools = state.tools.map((row) =>
              body.enabled && body.names.includes(row.name)
                ? { ...row, state: "approved", present: true }
                : row,
            );
          }
          if (subpath.endsWith("/proxy/approve")) {
            const body = JSON.parse(String(args.body)) as { names: string[] };
            state.tools = state.tools.map((row) =>
              body.names.includes(row.name) ? { ...row, state: "approved" } : row,
            );
          }
          if (subpath.endsWith("/proxy/reject")) {
            const body = JSON.parse(String(args.body)) as { names: string[] };
            state.tools = state.tools.map((row) =>
              body.names.includes(row.name) ? { ...row, state: "rejected" } : row,
            );
          }
          return { status: 200, body: state };
        },
      },
    },
  });
  return { calls, state };
}

function tool(name: string, state: string, category: string) {
  return {
    name,
    label: name[0].toUpperCase() + name.slice(1),
    description: `What ${name} does`,
    previousDescription: state === "changed" ? `Old ${name} description` : null,
    schema: { type: "object", properties: { current: { type: "string" } } },
    previousSchema: state === "changed" ? { type: "object", properties: { old: { type: "string" } } } : null,
    category,
    state,
    present: state !== "missing",
    updatedAt: "",
  };
}

function integration(): Integration {
  return {
    id: "i1",
    name: "Notion",
    type: "mcp",
    config: {},
    toolConfig: {},
    token: "t",
    createdAt: "",
    approvals: { ask: true, allow: [], deny: [] },
  };
}

const signedIn: SignIn = { kind: "oauth", status: "connected", required: "oauth" };

/** Mounted in the document so focus behaves the way it does on the real screen. */
function mount(auth: SignIn, tools: Row[]) {
  const { calls, state } = host(auth, tools);
  const root = document.createElement("div");
  document.body.replaceChildren(root);
  const conn = integration();
  mountServerTools(root, conn);
  return { root, calls, state, conn, settled: new Promise((done) => setTimeout(done, 10)) };
}

const settle = () => new Promise((done) => setTimeout(done, 10));

const buttonLabels = (root: HTMLElement) =>
  [...root.querySelectorAll("button")].map((b) => b.textContent);

const ticks = (root: HTMLElement) => [
  ...root.querySelectorAll<HTMLInputElement>(".tool-row input"),
];

const subpaths = (calls: Array<Record<string, unknown>>) =>
  calls.map((c) => String(c.subpath ?? ""));

describe("mountServerTools", () => {
  test("automatic approval survives reopening and leaves new tools off", async () => {
    const { root, conn, settled } = mount(signedIn, [tool("search", "new", "read")]);
    await settled;
    const setting = () => root.querySelector<HTMLInputElement>("input:not([data-tool])")!;
    expect(setting().checked).toBe(false);
    for (const enabled of [true, false]) {
      setting().click();
      await settle();
      mountServerTools(root, conn);
      await settle();
      expect(setting().checked).toBe(enabled);
      expect(ticks(root)[0].checked).toBe(false);
    }
  });

  test("checking and clearing a tool keeps every row in place", async () => {
    const { root, settled } = mount(signedIn, [
      tool("search", "new", "read"),
      tool("edit", "new", "write"),
      tool("old", "missing", "read"),
      tool("moved", "changed", "write"),
    ]);
    await settled;
    const order = () => [...root.querySelectorAll(".tool-id")].map((el) => el.textContent);
    const initial = order();
    for (const enabled of [true, false]) {
      root.querySelector<HTMLInputElement>('[data-tool="edit"]')!.click();
      await settle();
      expect(root.querySelector<HTMLInputElement>('[data-tool="edit"]')!.checked).toBe(enabled);
      expect(order()).toEqual(initial);
    }
  });

  test("one tick turns a tool on, and nothing else is offered", async () => {
    const { root, calls, conn, settled } = mount(signedIn, [tool("search", "new", "read")]);
    await settled;

    expect(buttonLabels(root)).toEqual(["Sign out", "Check for new tools"]);
    const [tick] = ticks(root);
    expect(tick.checked).toBe(false);
    expect(tick.disabled).toBe(false);

    tick.checked = true;
    tick.dispatchEvent(new Event("change"));
    await settle();

    const enable = calls.find((c) => String(c.subpath ?? "").endsWith("/proxy/enable"));
    expect(JSON.parse(String(enable?.body))).toEqual({ names: ["search"], enabled: true });
    expect(conn.toolConfig.search).toEqual({ enabled: true, settings: {} });
    expect(ticks(root)[0].checked).toBe(true);
    expect(document.activeElement).toBe(ticks(root)[0]);
    expect(root.textContent).toContain("1 of 1 tools available to the agent.");
  });

  test("unticking turns a tool off and leaves it ready to go back on", async () => {
    const { root, calls, conn, settled } = mount(signedIn, [tool("search", "approved", "read")]);
    conn.toolConfig.search = { enabled: true, settings: {} };
    await settled;

    const [tick] = ticks(root);
    expect(tick.checked).toBe(true);
    tick.checked = false;
    tick.dispatchEvent(new Event("change"));
    await settle();

    const enable = calls.filter((c) => String(c.subpath ?? "").endsWith("/proxy/enable"));
    expect(JSON.parse(String(enable[0].body))).toEqual({ names: ["search"], enabled: false });
    expect(conn.toolConfig.search).toEqual({ enabled: false, settings: {} });
    expect(ticks(root)[0].checked).toBe(false);
  });

  test("a changed tool shows its diff and can be approved without changing its settings", async () => {
    const { root, calls, conn, settled } = mount(signedIn, [tool("moved", "changed", "write")]);
    conn.toolConfig.moved = { enabled: true, settings: { mode: "safe" } };
    await settled;

    expect(ticks(root)).toHaveLength(0);
    expect(root.textContent).toContain("Review changes");
    expect(root.textContent).toContain("Input schema changed");
    expect(root.querySelector("details")?.open).toBe(true);
    expect(root.textContent).toContain("0 of 1 tools available to the agent.");

    [...root.querySelectorAll("button")].find((button) => button.textContent === "Approve change")?.click();
    await settle();

    const approve = calls.find((c) => String(c.subpath ?? "").endsWith("/proxy/approve"));
    expect(JSON.parse(String(approve?.body))).toEqual({ names: ["moved"] });
    expect(conn.toolConfig.moved).toEqual({ enabled: true, settings: { mode: "safe" } });
    expect(root.querySelector(".tool-row .ui-badge")).toBeNull();
    expect(ticks(root)[0].checked).toBe(true);
  });

  test("one action approves every changed tool and keeps each tool's settings", async () => {
    const rows = Array.from({ length: 8 }, (_, index) => tool(`tool_${index}`, "changed", "read"));
    const { root, conn, settled } = mount(signedIn, [...rows, tool("new", "new", "read")]);
    for (const row of rows) conn.toolConfig[row.name] = { enabled: true, settings: { limit: "10" } };
    await settled;

    const action = [...root.querySelectorAll("button")].find((button) => button.textContent?.startsWith("Approve all changed tools"));
    action?.click();
    await settle();

    expect(ticks(root).filter((tick) => tick.checked)).toHaveLength(8);
    expect(root.querySelector('[data-tool="new"]')?.closest(".tool-row")?.querySelector(".ui-badge")).not.toBeNull();
    expect(Object.values(conn.toolConfig).every((config) => config.enabled && config.settings.limit === "10")).toBe(true);
    expect(root.textContent).toContain("8 of 9 tools available to the agent.");
  });

  test("rejecting one change leaves that tool off", async () => {
    const { root, calls, conn, settled } = mount(signedIn, [tool("changed", "changed", "write")]);
    conn.toolConfig.changed = { enabled: true, settings: { mode: "safe" } };
    await settled;

    [...root.querySelectorAll("button")].find((button) => button.textContent === "Reject change")?.click();
    await settle();

    expect(calls.some((call) => String(call.subpath ?? "").endsWith("/proxy/reject"))).toBe(true);
    expect(conn.toolConfig.changed).toEqual({ enabled: false, settings: { mode: "safe" } });
    expect(ticks(root)).toHaveLength(0);
    expect(root.textContent).toContain("Rejected");
  });

  test("a server Pluk can reach with nothing listed is asked exactly once", async () => {
    const { root, calls, settled } = mount(signedIn, []);
    await settled;
    await settle();

    expect(subpaths(calls).filter((s) => s.endsWith("/proxy/refresh"))).toHaveLength(1);
    expect(root.textContent).toContain("This server offers no tools yet.");
  });

  test("finishing the sign-in brings the tools in without a click", async () => {
    const realSetInterval = globalThis.setInterval;
    globalThis.setInterval = ((fn: () => void) => realSetInterval(fn, 1)) as never;
    try {
      const { root, calls, state, settled } = mount(
        { kind: "oauth", status: "not_connected", required: "oauth" },
        [],
      );
      await settled;
      expect(root.querySelector(".tool-name")).toBeNull();

      [...root.querySelectorAll("button")].find((b) => b.textContent === "Sign in")?.click();
      await settle();
      const before = calls.length;
      state.auth = signedIn;
      state.tools = [tool("search", "new", "read")];
      await settle();

      expect(subpaths(calls.slice(before)).some((s) => s.endsWith("/proxy/tools"))).toBe(true);
      expect([...root.querySelectorAll(".tool-name")].map((n) => n.textContent)).toEqual(["Search"]);
    } finally {
      globalThis.setInterval = realSetInterval;
    }
  });

  test("a server that lets anyone in offers no sign-in at all", async () => {
    const { root, settled } = mount({ kind: "none", status: "not_connected", required: "none" }, [
      tool("search", "approved", "read"),
    ]);
    await settled;

    expect(root.textContent).toContain("This server does not ask you to sign in.");
    expect(root.querySelector(".browser-status")).toBeNull();
    expect(buttonLabels(root)).not.toContain("Sign in");
    expect([...root.querySelectorAll(".tool-name")].map((n) => n.textContent)).toEqual(["Search"]);
  });

  test("a server that only takes a token says where to put it", async () => {
    const { root, settled } = mount(
      { kind: "none", status: "not_connected", required: "token" },
      [],
    );
    await settled;

    expect(root.textContent).toContain(
      "This server needs a token. Add one in this integration's settings.",
    );
    expect(buttonLabels(root)).not.toContain("Sign in");
  });

  test("a server that hands out no client IDs asks for one before the sign-in", async () => {
    const { root, settled } = mount(
      { kind: "none", status: "not_connected", required: "oauth", needsClientId: true },
      [],
    );
    await settled;

    expect(root.textContent).toContain(
      "This server needs a client ID. Add one in this integration's settings, then sign in.",
    );
    expect(buttonLabels(root)).not.toContain("Sign in");
  });

  test("an expired sign-in warns and offers a way back", async () => {
    const { root, settled } = mount(
      { kind: "oauth", status: "reconnect_needed", required: "oauth" },
      [],
    );
    await settled;

    expect(root.querySelector(".browser-status-disconnected")).not.toBeNull();
    expect(root.textContent).toContain("Your sign-in has expired");
    expect(buttonLabels(root)).toContain("Sign in again");
  });

  test("signing in sends the user to the browser", async () => {
    const { root, calls, settled } = mount(
      { kind: "oauth", status: "not_connected", required: "oauth" },
      [],
    );
    await settled;

    const signIn = [...root.querySelectorAll("button")].find((b) => b.textContent === "Sign in");
    expect(signIn).toBeDefined();
    signIn?.click();
    await settle();

    expect(calls.some((c) => c.cmd === "open_external")).toBe(true);
  });

  test("a first run ticks nothing, whatever the server says its tools do", async () => {
    const { root, calls, settled } = mount(signedIn, [
      tool("search", "new", "read"),
      tool("write", "new", "write"),
    ]);
    await settled;

    expect(ticks(root).map((t) => t.checked)).toEqual([false, false]);
    expect(subpaths(calls).some((s) => s.endsWith("/proxy/enable"))).toBe(false);
    expect(root.textContent).toContain("0 of 2 tools available to the agent.");
  });

  test("a server it cannot reach explains itself and offers a retry", async () => {
    Object.assign(window, {
      __TAURI__: { core: { invoke: async () => Promise.reject(new Error("connection refused")) } },
    });
    const root = document.createElement("div");
    mountServerTools(root, integration());
    await settle();

    expect(root.textContent).toContain("Pluk could not reach this server.");
    expect(buttonLabels(root)).toContain("Try again");
  });

  test("a route that refuses is shown in its own words", async () => {
    Object.assign(window, {
      __TAURI__: {
        core: {
          invoke: async () => ({ status: 502, body: { ok: false, error: "The server timed out" } }),
        },
      },
    });
    const root = document.createElement("div");
    mountServerTools(root, integration());
    await settle();

    expect(root.textContent).toContain("The server timed out");
  });
});
