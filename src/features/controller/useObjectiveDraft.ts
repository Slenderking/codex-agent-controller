import { useRef, useState } from "react";
import type { ObjectiveModelSettings } from "./types";

type Fields = {
  threadId: string;
  objective: string;
  criteria: string;
  command: string;
  budget: string;
  objectiveModel: string;
  objectiveEffort: string;
  modelFallback: string;
};

type Draft = Fields & { files: string[]; isolated?: boolean };
type Drafts = { adopt: boolean; new?: Draft; existing?: Draft };

function readDrafts(key: string, adopt: boolean): Drafts {
  try {
    const saved = JSON.parse(localStorage.getItem(key) ?? "null");
    if (saved && typeof saved.adopt === "boolean") return saved;
  } catch {
    // Missing or malformed local data should not prevent editing a draft.
  }
  return { adopt };
}

export function useObjectiveDraft(
  workspaceId: string,
  conversation?: { id: string; objective: string; modelSettings?: ObjectiveModelSettings },
) {
  const key = `controller.objective-draft.v1:${JSON.stringify([workspaceId, conversation?.id ?? null])}`;
  const [drafts, setDrafts] = useState(() => readDrafts(key, Boolean(conversation)));
  const latest = useRef(drafts);
  const [draftError, setDraftError] = useState("");
  const adopt = Boolean(conversation) || drafts.adopt;
  const mode = adopt ? "existing" : "new";
  const draft: Draft = drafts[mode] ?? {
    threadId: "", objective: conversation?.objective ?? "", criteria: "", command: "",
    budget: adopt ? "" : "50000", objectiveModel: conversation?.modelSettings?.model ?? "",
    objectiveEffort: conversation?.modelSettings?.reasoningEffort ?? "",
    modelFallback: conversation?.modelSettings?.fallback ?? "eligibleAlternative", files: [],
  };
  const save = (next: Drafts) => {
    latest.current = next;
    setDrafts(next);
    try {
      localStorage.setItem(key, JSON.stringify(next));
      setDraftError("");
    } catch {
      setDraftError("This objective draft could not be saved locally.");
    }
  };
  return {
    adopt, draft, draftError,
    setAdopt: (adopt: boolean) => save({ ...latest.current, adopt }),
    updateDraft: (fields: Partial<Draft>) =>
      save({ ...latest.current, [mode]: { ...draft, ...latest.current[mode], ...fields } }),
    clearDraft: () => {
      if (latest.current[mode] === drafts[mode]) {
        save({ ...latest.current, adopt: Boolean(conversation), [mode]: undefined });
      }
    },
  };
}
