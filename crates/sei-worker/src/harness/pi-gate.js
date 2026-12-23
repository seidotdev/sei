// The tools Pi gets from Sei. Pi has no sandbox of its own, so outside one of Sei's these are its
// only tools, and none of them touches a file here: each call goes to the Worker, which alone
// opens anything. This limits what Pi offers its model; it does not isolate the Pi process.
// The Worker sets in front of this: `DIARY`, the tools that look up the Session's history, and
// `SANDBOX`, which says if it runs in one, and `MODEL`, which says where the model is asked if that
// goes through Sei. Pi's own tools are free in a sandbox, so the file tools are left out.
const path = { type: "string", description: "Path inside the workspace" };
const FILES = {
	sei_read: {
		description: "Read a UTF-8 text file in the workspace. Long files come in parts; pass `offset` to go on.",
		properties: { path, offset: { type: "integer", description: "First line, from 1" } },
		required: ["path"],
	},
	sei_list: {
		description: "List a folder in the workspace. Folders end in /, symbolic links in @ and are not followed.",
		properties: { path },
		required: [],
	},
	sei_write: {
		description: "Create a file in the workspace, or replace all of its text. Missing folders are created.",
		properties: { path, content: { type: "string" } },
		required: ["path", "content"],
	},
	sei_edit: {
		description: "Replace `old` with `new` in a workspace file. `old` must occur exactly once.",
		properties: { path, old: { type: "string" }, new: { type: "string" } },
		required: ["path", "old", "new"],
	},
};

const TOOLS = SANDBOX ? DIARY : { ...DIARY, ...FILES };

export default function (pi) {
	if (MODEL) {
		pi.registerProvider(MODEL.provider, { baseUrl: MODEL.url, apiKey: "$SEI_LLM_TOKEN" });
	}
	for (const [name, { description, properties, required }] of Object.entries(TOOLS)) {
		pi.registerTool({
			name,
			label: name,
			description,
			promptSnippet: description,
			parameters: { type: "object", properties, required, additionalProperties: false },
			async execute(id, params, signal, _onUpdate, ctx) {
				const request = JSON.stringify({ id, tool: name, params });
				const answer = await ctx.ui.input("sei.file", request, { signal });
				if (answer === undefined) throw new Error("not authorized");
				const { ok, text } = JSON.parse(answer);
				if (!ok) throw new Error(text);
				return { content: [{ type: "text", text }], details: {} };
			},
		});
	}
	pi.on("tool_call", (event) => {
		if (!SANDBOX && !Object.hasOwn(TOOLS, event.toolName)) return { block: true, reason: "not authorized" };
	});
	// Asked before every prompt. The entry marks the turn in Pi's own session file.
	pi.registerCommand("sei-gate", {
		description: "Report the active tools to Sei",
		handler: async (turn, ctx) => {
			pi.appendEntry("sei.turn", { id: turn });
			const tools = pi.getAllTools().map((t) => ({ name: t.name, path: t.sourceInfo.path }));
			ctx.ui.notify(JSON.stringify({ gate: turn, active: pi.getActiveTools(), tools }));
		},
	});
}
