import { SettingsDialog } from "../components/SettingsDialog";
import { useUpdater } from "../hooks/useUpdater";
import { useBackend } from "../lib/backend";

export function SettingsDialogWithUpdater({ onClose }: { onClose(): void }) {
  const updater = useUpdater(useBackend());
  return <SettingsDialog updater={updater} onClose={onClose} />;
}
