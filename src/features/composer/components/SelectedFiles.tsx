import { FileText, X } from "lucide-react";

export function fileLabel(path: string) {
  return path.split(/[\\/]/).pop() || path;
}

export function SelectedFiles({ files, disabled, onRemove }: {
  files: string[];
  disabled?: boolean;
  onRemove?: (path: string) => void;
}) {
  if (!files.length) return null;
  return <ul className="selected-files" aria-label="Attached files">
    {files.map((path) => <li key={path} title={path}>
      <FileText size={14} aria-hidden />
      <span>{fileLabel(path)}</span>
      {onRemove && <button type="button" className="ghost" disabled={disabled}
        aria-label={`Remove ${fileLabel(path)}`} onClick={() => onRemove(path)}>
        <X size={14} aria-hidden />
      </button>}
    </li>)}
  </ul>;
}
