import { Alert, Box, Button, CircularProgress, Typography } from "@mui/material";
import { invoke } from "@tauri-apps/api/core";
import { version } from "@tauri-apps/plugin-os";
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useWindowFocus } from "../hooks/useWindowFocus";

type ProviderStatus = "ready" | "needs_enablement" | "disconnected";

export default function FileProviderSetup({ driveId, onReady }: { driveId: string; onReady: () => void }) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<ProviderStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  const [opening, setOpening] = useState(false);
  const pending = useRef({ generation: 0, inFlight: false });

  const checkStatus = useCallback(async () => {
    const request = pending.current;
    if (request.inFlight) return;
    request.inFlight = true;
    const generation = ++request.generation;
    setChecking(true);
    setError(null);
    try {
      const current = await invoke<ProviderStatus>("check_file_provider_setup", { driveId });
      if (generation !== request.generation) return;
      setStatus(current);
      if (current === "ready") onReady();
    } catch (error) {
      if (generation === request.generation) setError(String(error));
    } finally {
      if (generation === request.generation) {
        request.inFlight = false;
        setChecking(false);
      }
    }
  }, [driveId, onReady]);

  useEffect(() => {
    const request = pending.current;
    checkStatus();
    return () => {
      request.generation++;
      request.inFlight = false;
    };
  }, [checkStatus]);
  useWindowFocus(checkStatus, setError);

  const openSettings = async () => {
    setOpening(true);
    setError(null);
    try {
      await invoke("open_file_provider_settings");
    } catch (error) {
      setError(String(error));
    } finally {
      setOpening(false);
    }
  };

  return (
    <Box sx={{ width: "100%", display: "flex", flexDirection: "column", gap: 2 }}>
      <Typography id="provider-setup-dialog-title" variant="h5" component="h1" textAlign="center" fontWeight={500}>
        {t("macOS.setupTitle")}
      </Typography>
      <Typography variant="body2" color="text.secondary">
        {t("macOS.setupSaved")}
      </Typography>
      {error && <Alert severity="error">{error}</Alert>}
      {status === null && !error && <CircularProgress size={32} sx={{ alignSelf: "center" }} />}
      {status === "disconnected" && (
        <Alert severity="error">{t("macOS.providerDisconnected")}</Alert>
      )}
      {status === "needs_enablement" && (
        <>
          <Typography variant="body2">
            {t(Number.parseInt(version(), 10) >= 15 ? "macOS.enableSteps" : "macOS.enableStepsLegacy")}
          </Typography>
          <Typography variant="body2" color="text.secondary">{t("macOS.setupResume")}</Typography>
          <Button variant="contained" size="large" loading={opening} onClick={openSettings}>
            {t("macOS.openSystemSettings")}
          </Button>
        </>
      )}
      <Button variant="outlined" disabled={checking} onClick={checkStatus}
        startIcon={checking ? <CircularProgress size={16} color="inherit" /> : undefined}>
        {t(checking ? "macOS.checkingProvider" : "macOS.recheckProvider")}
      </Button>
    </Box>
  );
}
