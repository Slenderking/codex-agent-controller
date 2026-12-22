import type { AccessMode } from "@/types";
import type { RunSpec } from "./types";

export function ObjectiveZipReview({ spec, checkout, accessMode, busy, onStart, onCancel }: {
  spec: RunSpec;
  checkout: string;
  accessMode?: AccessMode;
  busy: boolean;
  onStart: () => void;
  onCancel: () => void;
}) {
  return <section className="controller-panel-body" aria-label="Review ZIP objective">
    <strong>Review ZIP objective</strong>
    <div className="controller-path">{checkout}</div>
    {accessMode && <div>{accessMode === "full-access" ? "Full access" : accessMode === "read-only" ? "Read only" : "Use current Codex access settings"}</div>}
    <div>{spec.objective}</div>
    <div>Acceptance criteria</div>
    <div>{spec.criteria}</div>
    <div>Verification command and arguments</div>
    <pre className="controller-path">{JSON.stringify(spec.verificationCommand, null, 2)}</pre>
    <div>{spec.tokenBudget > 0 ? `Token budget · ${spec.tokenBudget.toLocaleString()}` : "Keep the existing objective without a token budget"}</div>
    {spec.modelSettings && <div>
      {spec.modelSettings.model ?? "Workspace model"} · {spec.modelSettings.reasoningEffort ?? "Default effort"} · {
        spec.modelSettings.fallback === "requireSelection" ? "Pause if unavailable" : "Eligible fallback allowed"
      }
    </div>}
    <div className="controller-actions">
      <button type="button" className="primary" disabled={busy || accessMode === "read-only"} onClick={onStart}>Authorize and start</button>
      <button type="button" className="ghost" disabled={busy} onClick={onCancel}>Cancel</button>
    </div>
  </section>;
}
