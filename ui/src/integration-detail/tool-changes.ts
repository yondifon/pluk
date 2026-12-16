import { createButton } from "../primitives";
import { toast } from "../toast";
import { callProxyApi as call } from "./proxy-api";
import type { ProxyToolRow } from "./proxy-tools";

export type ToolList = { tools: ProxyToolRow[]; keepChangedToolsEnabled?: boolean };

export function toolChanges(
  id: string,
  working: (run: () => Promise<void>) => Promise<void>,
  onApproved: (rows: ProxyToolRow[]) => void,
) {
  let keepEnabled = false;

  async function save(enabled: boolean) {
    const result = await call<{ keepChangedToolsEnabled: boolean }>(
      id, "POST", "/proxy/keep-enabled", { enabled },
    );
    if (result.ok) keepEnabled = result.value.keepChangedToolsEnabled;
    else toast.error("Pluk could not save this setting", { description: result.error });
  }

  async function approve(names: string[]) {
    const result = await call<ToolList>(id, "POST", "/proxy/approve", { names });
    if (result.ok) onApproved(result.value.tools);
    else toast.error("Pluk could not approve these tools", { description: result.error });
  }

  function controls(rows: ProxyToolRow[], busy: boolean) {
    const controls = document.createDocumentFragment();
    const label = document.createElement("label");
    label.className = "tool-head";
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.checked = keepEnabled;
    toggle.disabled = busy;
    toggle.addEventListener("change", () => void working(() => save(toggle.checked)));
    label.append(toggle, "Keep changed tools enabled");
    const hint = document.createElement("p");
    hint.className = "hint";
    hint.textContent = "Automatically approve changes to enabled tools. New tools stay off.";
    controls.append(label, hint);

    const changed = rows.filter((row) => row.state === "changed").map((row) => row.name);
    if (changed.length) {
      const button = createButton(`Approve all changed tools (${changed.length})`, {
        variant: "primary",
        onClick: () => void working(() => approve(changed)),
      });
      button.disabled = busy;
      controls.append(button);
    }
    return controls;
  }

  return {
    approve,
    controls,
    load(list: ToolList) {
      if (list.keepChangedToolsEnabled !== undefined) keepEnabled = list.keepChangedToolsEnabled;
    },
  };
}
