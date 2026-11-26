import { invoke } from "../host";
import { confirmModal } from "../modal";
import { createBadge, createButton, createCard } from "../primitives";
import { toast } from "../toast";
import { callProxyApi as call } from "./proxy-api";
import {
  awaitingSignIn,
  canEnable,
  orderedProxyTools,
  pendingOffNote,
  signInView,
  stateBadge,
  stateNote,
  type ProxyToolRow,
  type SignIn,
  type SignInStatus,
} from "./proxy-tools";
import type { Integration } from "./types";
import { pollWhileVisible } from "../windowVisibility";

const SIGN_IN_POLL_MS = 2000;
const SIGN_IN_GIVE_UP_MS = 10 * 60 * 1000;

function line(text: string, className: string): HTMLParagraphElement {
  const el = document.createElement("p");
  el.className = className;
  el.textContent = text;
  return el;
}

function schemaChanges(previous: unknown, current: unknown): string[] {
  const flatten = (value: unknown, prefix = ""): Map<string, string> => {
    const entries = new Map<string, string>();
    if (value && typeof value === "object" && !Array.isArray(value)) {
      for (const [key, child] of Object.entries(value)) {
        for (const [path, item] of flatten(child, prefix ? `${prefix}.${key}` : key)) entries.set(path, item);
      }
    } else if (Array.isArray(value)) {
      entries.set(prefix || "$", JSON.stringify(value));
    } else entries.set(prefix || "$", JSON.stringify(value) ?? String(value));
    return entries;
  };
  const before = flatten(previous);
  const after = flatten(current);
  const changed = [...new Set([...before.keys(), ...after.keys()])]
    .filter((path) => before.get(path) !== after.get(path))
    .sort();
  const lines = changed.slice(0, 5).flatMap((path) => [
    ...(before.has(path) ? [`− ${path}: ${before.get(path)}`] : []),
    ...(after.has(path) ? [`+ ${path}: ${after.get(path)}`] : []),
  ]);
  if (changed.length > 5) lines.push("…more changes");
  return lines;
}

function card(title: string): { el: HTMLElement; body: HTMLElement } {
  const el = createCard(title);
  const body = document.createElement("div");
  el.appendChild(body);
  return { el, body };
}

/**
 * The tools an MCP server offers, and the sign-in that reveals them.
 *
 * The two sit together because one causes the other: nothing is listed until
 * the server lets Pluk in. Each tool then carries one tick, which pins the
 * definition the server offers now and switches the tool on together.
 */
export function mountServerTools(
  container: HTMLElement,
  integration: Integration,
  onStatusChange?: (status: { signedIn: boolean; toolCount: number }) => void,
): { destroy: () => void } {
  container.innerHTML = "";
  container.className = "tools-tab stack-lg";

  const signIn = card("Server");
  const tools = card("Tools");
  const pendingNote = line("", "hint");
  pendingNote.hidden = true;
  tools.el.appendChild(pendingNote);
  container.append(signIn.el, tools.el);

  let alive = true;
  let auth: SignIn | null = null;
  let authError: string | null = null;
  let rows: ProxyToolRow[] | null = null;
  let toolsError: string | null = null;
  let busy = false;
  let waitingForBrowser = false;
  let discovered = false;
  let stopPoll: (() => void) | null = null;

  async function loadAuth(): Promise<void> {
    const result = await call<{ auth: SignIn }>(integration.id, "GET", "/proxy/auth");
    if (!alive) return;
    auth = result.ok ? result.value.auth : null;
    authError = result.ok ? null : result.error;
  }

  async function loadTools(subpath = "/proxy/tools", method = "GET"): Promise<void> {
    const result = await call<{ tools: ProxyToolRow[] }>(integration.id, method, subpath);
    if (!alive) return;
    if (!result.ok) {
      toolsError = result.error;
      return;
    }
    rows = result.value.tools;
    toolsError = null;
  }

  /**
   * A server Pluk can already reach, with nothing listed, is asked without a
   * click. Once per panel: a server that keeps answering with nothing must not
   * turn the screen into a loop.
   */
  async function discoverOnce(): Promise<void> {
    if (discovered || !rows || rows.length) return;
    if (!auth || awaitingSignIn(auth)) return;
    discovered = true;
    await loadTools("/proxy/refresh", "POST");
  }

  async function working(run: () => Promise<void>): Promise<void> {
    busy = true;
    render();
    await run();
    if (!alive) return;
    busy = false;
    render();
  }

  function pollUntilSignedIn(): void {
    stopPoll?.();
    const startedAt = Date.now();
    waitingForBrowser = true;
    const stop = pollWhileVisible(() => {
      if (Date.now() - startedAt > SIGN_IN_GIVE_UP_MS) {
        stopPoll?.();
        return render();
      }
      void (async () => {
        await loadAuth();
        if (!alive) return;
        if (auth?.status !== "connected") return render();
        stopPoll?.();
        rows = null;
        render();
        await loadTools();
        await discoverOnce();
        render();
      })();
    }, SIGN_IN_POLL_MS);
    stopPoll = () => {
      stop();
      stopPoll = null;
      waitingForBrowser = false;
    };
  }

  async function startSignIn(): Promise<void> {
    const started = await call<{ authorizeUrl: string }>(
      integration.id,
      "POST",
      "/proxy/oauth/start",
    );
    if (!alive) return;
    if (!started.ok) {
      toast.error("Pluk could not start the sign-in", { description: started.error });
      return;
    }
    await invoke("open_external", { url: started.value.authorizeUrl });
    if (alive) pollUntilSignedIn();
  }

  async function signOut(): Promise<void> {
    const result = await call(integration.id, "POST", "/proxy/disconnect");
    if (!alive) return;
    if (!result.ok) {
      toast.error("Pluk could not sign you out", { description: result.error });
      return;
    }
    await Promise.all([loadAuth(), loadTools()]);
  }

  /**
   * One tick, one call. The route answers with the list as it now stands, and
   * `toolConfig` is the same object the shell holds for this integration, so
   * writing into it keeps the list behind the detail screen in step without a
   * reload that would tear this panel down.
   */
  async function setEnabled(name: string, on: boolean): Promise<void> {
    const result = await call<{ tools: ProxyToolRow[] }>(integration.id, "POST", "/proxy/enable", {
      names: [name],
      enabled: on,
    });
    if (!alive) return;
    if (result.ok) {
      rows = result.value.tools;
      const before = integration.toolConfig[name];
      integration.toolConfig[name] = { enabled: on, settings: before?.settings ?? {} };
    } else {
      toast.error("Pluk could not save that", { description: result.error });
    }
    render();
    // The list is rebuilt around the answer, so the tick the user just pressed
    // is a new element. Keyboard focus follows it rather than falling to the top.
    [...tools.body.querySelectorAll<HTMLInputElement>("input[data-tool]")]
      .find((tick) => tick.dataset.tool === name)
      ?.focus();
  }

  async function approve(names: string[]): Promise<void> {
    const result = await call<{ tools: ProxyToolRow[] }>(integration.id, "POST", "/proxy/approve", { names });
    if (!alive) return;
    if (result.ok) rows = result.value.tools;
    else toast.error("Pluk could not approve these tools", { description: result.error });
    render();
  }

  async function reject(name: string): Promise<void> {
    const result = await call<{ tools: ProxyToolRow[] }>(integration.id, "POST", "/proxy/reject", { names: [name] });
    if (!alive) return;
    if (result.ok) {
      rows = result.value.tools;
      const before = integration.toolConfig[name];
      integration.toolConfig[name] = { enabled: false, settings: before?.settings ?? {} };
    } else toast.error("Pluk could not reject this tool", { description: result.error });
    render();
  }

  function statusBadge(status: SignInStatus): HTMLElement {
    const settled = status === "connected";
    const badge = createBadge(settled ? "Signed in" : "Not signed in");
    badge.classList.add(
      "browser-status",
      settled ? "browser-status-connected" : "browser-status-disconnected",
    );
    const dot = document.createElement("span");
    dot.className = "browser-status-dot";
    dot.setAttribute("aria-hidden", "true");
    badge.prepend(dot);
    return badge;
  }

  function renderSignIn(): void {
    signIn.body.innerHTML = "";
    if (authError) {
      signIn.body.append(line("Pluk could not reach this server.", "empty"), line(authError, "hint"));
      return;
    }
    if (!auth) {
      signIn.body.appendChild(line("Loading…", "hint"));
      return;
    }

    const view = signInView(auth);
    if (view.status) {
      const statusLine = actionRow(statusBadge(view.status));
      statusLine.setAttribute("role", "status");
      signIn.body.appendChild(statusLine);
    }
    signIn.body.appendChild(line(view.message, "hint"));

    if (waitingForBrowser) {
      const stop = createButton("Cancel", {
        onClick: () => {
          stopPoll?.();
          render();
        },
      });
      signIn.body.append(
        line("Finish signing in, then come back here.", "hint"),
        actionRow(stop),
      );
      return;
    }
    if (!view.action) return;
    const action =
      view.action === "sign-out"
        ? createButton("Sign out", {
            onClick: () =>
              confirmModal({
                title: "Sign out",
                message:
                  "Your agents lose this server’s tools until you sign in again. What you turned on is remembered.",
                confirmLabel: "Sign out",
                onConfirm: () => void working(signOut),
              }),
          })
        : createButton(view.action === "sign-in-again" ? "Sign in again" : "Sign in", {
            variant: "primary",
            onClick: () => void working(startSignIn),
          });
    action.disabled = busy;
    signIn.body.appendChild(actionRow(action));
  }

  /** A tool an agent can reach: pinned as the server describes it now, and on. */
  function isOn(row: ProxyToolRow): boolean {
    return canEnable(row.state) && (integration.toolConfig[row.name]?.enabled ?? false);
  }

  function toolControl(row: ProxyToolRow): HTMLElement | null {
    if (row.state === "missing" || row.state === "changed" || row.state === "rejected") return null;
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.checked = isOn(row);
    toggle.dataset.tool = row.name;
    toggle.setAttribute("aria-label", row.label);
    toggle.setAttribute("aria-describedby", `tool-desc-${row.name}`);
    toggle.addEventListener("change", () => void setEnabled(row.name, toggle.checked));
    return toggle;
  }

  function toolRow(row: ProxyToolRow): HTMLElement {
    const on = isOn(row);
    const el = document.createElement("div");
    el.className = "tool-row";
    // A tool still waiting on the user keeps full contrast. Only a settled one
    // dims when it is switched off, and a withdrawn one dims for good.
    if (row.state === "missing") el.classList.add("tool-gone");
    else if (canEnable(row.state)) el.classList.add(on ? "tool-on" : "tool-off");

    const control = toolControl(row);
    const head = document.createElement(control ? "label" : "div");
    head.className = "tool-head";
    if (control) head.appendChild(control);

    const name = document.createElement("span");
    name.className = "tool-name";
    name.textContent = row.label;
    const id = document.createElement("code");
    id.className = "tool-id tool-category mono";
    id.textContent = row.name;
    const category = document.createElement("span");
    category.className = "tool-category";
    category.textContent = row.category;
    head.append(name, id, category);
    const badge = stateBadge(row.state);
    if (badge) head.appendChild(createBadge(badge, row.state));
    el.appendChild(head);

    const body = document.createElement("div");
    body.className = "tool-body";
    const desc = document.createElement("div");
    desc.className = "tool-summary";
    desc.id = `tool-desc-${row.name}`;
    desc.textContent = row.description;
    body.appendChild(desc);
    const note = stateNote(row.state);
    if (note) body.appendChild(line(note, "tool-summary"));
    if (row.state === "changed" || row.state === "rejected") {
      const diff = document.createElement("details");
      diff.className = "tool-change-diff";
      diff.open = true;
      const summary = document.createElement("summary");
      summary.textContent = "Review changes";
      diff.appendChild(summary);
      if (row.state === "changed" && row.previousDescription == null && row.previousSchema == null) {
        diff.append(line("Earlier version isn't available. Review the current details before approving.", "tool-summary"));
      }
      if (row.previousDescription != null) {
        if (row.previousDescription !== row.description) {
          diff.append(line(`Before: ${row.previousDescription || "No description"}`, "tool-summary"));
          diff.append(line(`Now: ${row.description || "No description"}`, "tool-summary"));
        } else diff.append(line("Description unchanged.", "tool-summary"));
      }
      const changes = row.previousSchema == null ? [] : schemaChanges(row.previousSchema, row.schema);
      if (changes.length) {
        diff.append(line("Input schema changed", "tool-summary"));
        const schemaDiff = document.createElement("pre");
        schemaDiff.className = "tool-schema-diff";
        schemaDiff.textContent = changes.join("\n");
        diff.appendChild(schemaDiff);
      } else if (row.previousSchema != null) diff.append(line("Input schema unchanged.", "tool-summary"));
      body.appendChild(diff);
      const accept = createButton(row.state === "changed" ? "Approve change" : "Approve tool", {
        variant: "primary",
        onClick: () => void working(() => approve([row.name])),
      });
      accept.disabled = busy;
      if (row.state === "changed") {
        const decline = createButton("Reject change", { onClick: () => void working(() => reject(row.name)) });
        decline.disabled = busy;
        body.appendChild(actionRow(accept, decline));
      } else body.appendChild(actionRow(accept));
    }
    el.appendChild(body);
    return el;
  }

  function refreshButton(label: string): HTMLButtonElement {
    const button = createButton(label, {
      onClick: () => void working(() => loadTools("/proxy/refresh", "POST")),
    });
    button.disabled = busy;
    return button;
  }

  function actionRow(...controls: HTMLElement[]): HTMLElement {
    const el = document.createElement("div");
    el.className = "browser-status-line";
    el.append(...controls);
    return el;
  }

  /** What an empty list is waiting for, in the words of the step above it. */
  function waitingLine(): string {
    const action = auth ? signInView(auth).action : null;
    return action === "sign-in" || action === "sign-in-again"
      ? "Sign in above to see what this server offers."
      : "Finish the step above to see what this server offers.";
  }

  function renderTools(): void {
    tools.body.innerHTML = "";
    const pending = pendingOffNote(integration.pendingToolsOff, rows);
    pendingNote.textContent = pending ?? "";
    pendingNote.hidden = pending === null;
    if (toolsError) {
      tools.body.append(
        line("Pluk could not reach this server.", "empty"),
        line(toolsError, "hint"),
        actionRow(refreshButton("Try again")),
      );
      return;
    }
    if (!rows) {
      tools.body.appendChild(line("Loading…", "hint"));
      return;
    }
    if (!rows.length) {
      const waiting = auth ? awaitingSignIn(auth) : false;
      const empty = waiting ? waitingLine() : "This server offers no tools yet.";
      tools.body.appendChild(line(empty, "empty"));
      if (!waiting) tools.body.appendChild(actionRow(refreshButton("Check for new tools")));
      return;
    }

    const live = rows.filter(isOn).length;
    tools.body.appendChild(line(`${live} of ${rows.length} tools available to the agent.`, "hint"));

    for (const row of orderedProxyTools(rows)) tools.body.appendChild(toolRow(row));
    const changed = rows.filter((row) => row.state === "changed");
    if (changed.length) {
      const approveAll = createButton(`Approve all changes (${changed.length})`, {
        variant: "primary",
        onClick: () => void working(() => approve(changed.map((row) => row.name))),
      });
      approveAll.disabled = busy;
      tools.body.appendChild(actionRow(approveAll));
    }
    tools.body.appendChild(actionRow(refreshButton("Check for new tools")));
  }

  function render(): void {
    if (!alive) return;
    renderSignIn();
    renderTools();
  }

  function reportStatus(): void {
    onStatusChange?.({
      signedIn: auth ? !awaitingSignIn(auth) : false,
      toolCount: rows?.length ?? 0,
    });
  }

  render();
  void working(async () => {
    await Promise.all([loadAuth(), loadTools()]);
    await discoverOnce();
    reportStatus();
  });

  return {
    destroy() {
      alive = false;
      stopPoll?.();
      container.innerHTML = "";
    },
  };
}
