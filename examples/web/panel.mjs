// Panels in A2UI 1.0, drawn as text.

/** The steps of a JSON pointer such as `/branch`. */
function steps(path) {
  const parts = path.split("/").filter(Boolean);
  return parts.map((part) => part.replaceAll("~1", "/").replaceAll("~0", "~"));
}

/** The model with `value` at `path`. */
function changed(model, path, value) {
  const [first, ...rest] = steps(path);
  if (first === undefined) return value;
  const deeper = rest.map((step) => `/${step.replaceAll("~", "~0").replaceAll("/", "~1")}`).join("");
  const copy = Array.isArray(model) ? [...model] : { ...model };
  copy[first] = changed(copy[first], deeper, value);
  return copy;
}

/** What an ACTIVITY_SNAPSHOT shows: its parts, its data, and what Sei says about it. */
export function readPanel({ activityType, content }) {
  const panel = {
    ...content.sei,
    drawable: activityType === "a2ui-surface",
    surfaceId: undefined,
    parts: new Map(),
    model: {},
  };
  for (const { createSurface, updateComponents, updateDataModel } of content.a2ui_operations ?? []) {
    if (createSurface) {
      panel.surfaceId = createSurface.surfaceId;
      panel.model = createSurface.dataModel ?? {};
    }
    const parts = createSurface?.components ?? updateComponents?.components ?? [];
    for (const part of parts) panel.parts.set(part.id, part);
    if (updateDataModel) {
      panel.model = changed(panel.model, updateDataModel.path ?? "/", updateDataModel.value);
    }
  }
  return panel;
}

/** A value of a part: as it stands there, or from the data of the panel. */
function valueOf(panel, value) {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return value;
  if (!value["@path"]) throw new Error("this value has to be worked out, which this client cannot do");
  return steps(value["@path"]).reduce((found, step) => found?.[step], panel.model);
}

/** The lines of one part. Throws at a part that this client does not know. */
function drawPart(panel, id) {
  const part = panel.parts.get(id);
  const get = (name) => valueOf(panel, part[name]) ?? "";
  const drawAll = (ids) => ids.map((child) => drawPart(panel, child));
  switch (part?.component) {
    case "Text":
      return [get("text")];
    case "TextField":
      return [`${get("label")}: [${get("value")}]`];
    case "CheckBox":
      return [`[${get("value") ? "x" : " "}] ${get("label")}`];
    case "ChoicePicker": {
      const chosen = get("value");
      const options = part.options.map((option) => {
        const label = valueOf(panel, option.label);
        return chosen.includes(option.value) ? `(${label})` : label;
      });
      return [`${get("label")}: ${options.join(" | ")}`];
    }
    case "Button":
      return [`< ${drawPart(panel, part.child).join(" ")} >`];
    case "Divider":
      return ["---"];
    case "Card":
      return drawPart(panel, part.child);
    case "Row":
      return [drawAll(part.children).flat().join("  ")];
    case "Column":
      return drawAll(part.children).flat();
    case "List":
      return drawAll(part.children).map((lines) => `- ${lines.join("\n  ")}`);
    case "ApprovalSummary":
      return [`Waits for an approval: ${get("title")}`, ...(part.details ?? [])];
    default:
      throw new Error("this client does not know that part");
  }
}

/** The panel as text. Who made it stands above it, where the panel has no say. */
export function drawPanel(panel) {
  let lines = [panel.summary];
  if (panel.drawable) {
    try {
      lines = drawPart(panel, "root");
    } catch {
      // One part that this client cannot draw: show the summary, and nothing else of the panel.
    }
  }
  const text = [`[by ${panel.source.kind}]`, ...lines].join("\n");
  return text.replaceAll(/^/gm, "    | ");
}

/** What a request says in `forwardedProps.sei.a2ui` when the user presses the first button of a panel. */
export function press(panel) {
  const button = [...panel.parts.values()].find((part) => part.component === "Button");
  const { name, context = {} } = button.action.event;
  const values = Object.entries(context).map(([key, value]) => [key, valueOf(panel, value)]);
  const action = {
    name,
    surfaceId: panel.surfaceId,
    sourceComponentId: button.id,
    timestamp: new Date().toISOString(),
    context: Object.fromEntries(values),
  };
  const pressed = {
    instanceId: panel.instanceId,
    revision: panel.revision,
    message: { version: "1.0", action },
  };
  // Says which draft the user saw, so that nothing is sent that somebody changed meanwhile.
  if (panel.draft) pressed.draft = { id: panel.draft.id, revision: panel.draft.revision };
  return pressed;
}
