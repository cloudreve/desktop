import { Alert, Box, Button, Card, CardContent, CircularProgress, Stack, Typography } from "@mui/material";
import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { ask } from "@tauri-apps/plugin-dialog";
import { useWindowFocus } from "../hooks/useWindowFocus";
import { formatBytes } from "./popup/utils";
import NotificationPermission from "../common/NotificationPermission";

export interface ProviderConflict {
  drive_id: string;
  item_id: string;
  conflict_id: string;
  path: string;
  local_size: number;
  remote_size: number;
  remote_modified: string;
  waiting_for_system: boolean;
  error: string;
}

export default function Conflicts() {
  const { t } = useTranslation();
  const [conflicts, setConflicts] = useState<ProviderConflict[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const fetching = useRef(false);
  const refresh = useCallback(async () => {
    if (fetching.current) return;
    fetching.current = true;
    try {
      setConflicts(await invoke<ProviderConflict[]>("list_provider_conflicts"));
      setLoaded(true);
    } catch (error) { setError(String(error)); }
    finally { fetching.current = false; }
  }, []);
  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, 2000);
    return () => clearInterval(timer);
  }, [refresh]);
  useWindowFocus(refresh, setError);

  const choose = async (conflict: ProviderConflict, choice: string) => {
    if (!await ask(t(`macOS.conflicts.confirm.${choice}`), { title: t("macOS.conflicts.title"), kind: "warning" })) return;
    setBusy(conflict.conflict_id);
    setError(null);
    try {
      await invoke("resolve_provider_conflict", {
        driveId: conflict.drive_id, itemId: conflict.item_id, conflictId: conflict.conflict_id, choice,
      });
      await refresh();
    } catch (error) { setError(String(error)); }
    finally { setBusy(null); }
  };
  const backup = async (conflict: ProviderConflict) => {
    try {
      await invoke("open_conflict_backup", { driveId: conflict.drive_id, itemId: conflict.item_id, conflictId: conflict.conflict_id });
    } catch (error) { setError(String(error)); }
  };
  return <Box sx={{ p: 3 }}>
    <Typography variant="h5" sx={{ mb: 2 }}>{t("macOS.conflicts.title")}</Typography>
    <Typography variant="body2" color="text.secondary" sx={{ mb: 2 }}>{t("macOS.conflicts.description")}</Typography>
    <NotificationPermission />
    {error && <Alert severity="error" onClose={() => setError(null)} sx={{ mb: 2 }}>{error}</Alert>}
    {!loaded && !error && <CircularProgress />}
    {loaded && conflicts.length === 0 && <Alert severity="success">{t("macOS.conflicts.empty")}</Alert>}
    <Stack spacing={2}>
      {conflicts.map(conflict => <Card key={conflict.conflict_id} variant="outlined"><CardContent>
        <Typography sx={{ overflowWrap: "anywhere", mb: 1 }}>{conflict.path}</Typography>
        <Typography variant="body2" color="text.secondary">{t("macOS.conflicts.versions", {
          local: formatBytes(conflict.local_size), remote: formatBytes(conflict.remote_size),
          modified: new Date(conflict.remote_modified).toLocaleString(),
        })}</Typography>
        <Typography variant="body2" color="error" sx={{ mt: 1 }}>{conflict.error}</Typography>
        {conflict.waiting_for_system && <Alert severity="info" sx={{ mt: 1 }}>{t("macOS.conflicts.waiting")}</Alert>}
        <Box sx={{ mt: 2, display: "flex", flexWrap: "wrap", gap: 1 }}>
          {["save_as_new", "keep_remote", "overwrite_remote"].map(choice =>
            <Button key={choice} size="small" variant={choice === "save_as_new" ? "contained" : "outlined"}
              disabled={busy !== null}
              onClick={() => choose(conflict, choice)}>{t(`macOS.conflicts.choices.${choice}`)}</Button>
          )}
          <Button size="small" onClick={() => backup(conflict)}>{t("macOS.conflicts.backup")}</Button>
        </Box>
      </CardContent></Card>)}
    </Stack>
  </Box>;
}
