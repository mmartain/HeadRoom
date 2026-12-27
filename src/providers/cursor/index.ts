import type { ProviderPlugin } from "../types";

export const cursorPlugin: ProviderPlugin = {
  id: "cursor",
  displayName: "Grok Build",
  accentColor: "#e85d04",
  enabledByDefault: true,
  description: "Reads your local Grok Build session or an override token.",
  auth: {
    kind: "hybrid",
    local: {
      kind: "local_session",
      detectLabel: "Auto-detect Grok Build login from local session",
    },
    override: {
      kind: "secret",
      fields: [
        {
          key: "accessToken",
          label: "Access token override",
          secret: true,
          placeholder: "Optional — leave blank to use local session",
        },
      ],
    },
  },
};
