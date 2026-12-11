import { Alert, Box, Button, Typography } from "@mui/material";
import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useWindowFocus } from "../hooks/useWindowFocus";

type Permission = "not_determined" | "denied" | "authorized";

export default function NotificationPermission() {
  const { t } = useTranslation();
  const [permission, setPermission] = useState<Permission | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const refresh = useCallback(async () => {
    try {
      setPermission(await invoke<Permission>("provider_notification_status"));
      setError(null);
    } catch (error) { setError(String(error)); }
  }, []);
  useEffect(() => { refresh(); }, [refresh]);
  useWindowFocus(refresh, setError);

  const act = async () => {
    setBusy(true);
    try {
      if (permission === "denied") await invoke("open_notification_settings");
      else await invoke("enable_provider_notifications");
      await refresh();
    } catch (error) { setError(String(error)); }
    finally { setBusy(false); }
  };
  return <Box sx={{ mb: 2 }}>
    {error && <Alert severity="error">{error}</Alert>}
    {permission === "authorized" ? (
      <Typography variant="caption" color="text.secondary">{t("macOS.notifications.allowed")}</Typography>
    ) : (
      <Alert severity={permission === "denied" ? "warning" : "info"}>
        {t(permission === "denied" ? "macOS.conflicts.notificationsDenied" : "macOS.notifications.explanation")}
        <Box sx={{ mt: 1 }}>
          <Button size="small" loading={busy} onClick={act} disabled={permission === null}>
            {t(permission === "denied" ? "macOS.notifications.openSettings" : "macOS.notifications.request")}
          </Button>
          <Button size="small" onClick={refresh}>{t("macOS.recheckProvider")}</Button>
        </Box>
      </Alert>
    )}
  </Box>;
}
