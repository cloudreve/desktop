import {
  Alert,
  Box,
  Button,
  Checkbox,
  CircularProgress,
  Collapse,
  Dialog,
  DialogActions,
  DialogContent,
  DialogTitle,
  IconButton,
  InputAdornment,
  Radio,
  Typography,
} from "@mui/material";
import { ChevronRightRounded, ExpandMoreRounded, FolderRounded } from "@mui/icons-material";
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { useCallback, useEffect, useState, type FormEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { FilledTextField } from "../../common/StyledComponent";
import { folderState, join, toggleFolder } from "../../utils/folders";
import type { DriveInfo } from "./types";

interface FoldersProps {
  path: string;
  depth: number;
  load: (path: string) => Promise<string[]>;
  control: (path: string, name: string) => ReactNode;
}

function Folders({ path, depth, load, control }: FoldersProps) {
  const { t } = useTranslation();
  const [names, setNames] = useState<string[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});

  useEffect(() => {
    let closed = false;
    load(path).then(
      (names) => !closed && setNames(names),
      (error) => !closed && setError(String(error)),
    );
    return () => {
      closed = true;
    };
  }, [load, path]);

  if (error) return <Alert severity="error">{error}</Alert>;
  if (!names) return <CircularProgress size={20} sx={{ ml: depth * 3 + 1.5, my: 1 }} />;
  if (names.length === 0) {
    return (
      <Typography variant="body2" color="text.secondary" sx={{ pl: depth * 3 + 1.5, py: 1 }}>
        {t("settings.noFolders")}
      </Typography>
    );
  }
  return names.map((name) => {
    const child = join(path, name);
    return (
      <Box key={name}>
        <Box sx={{ display: "flex", alignItems: "center", pl: depth * 3 }}>
          <IconButton
            size="small"
            aria-label={name}
            aria-expanded={!!expanded[name]}
            onClick={() => setExpanded((old) => ({ ...old, [name]: !old[name] }))}
          >
            {expanded[name] ? <ExpandMoreRounded /> : <ChevronRightRounded />}
          </IconButton>
          {control(child, name)}
          <FolderRounded color="primary" sx={{ mx: 0.5 }} />
          <Typography variant="body2" noWrap>{name}</Typography>
        </Box>
        <Collapse in={!!expanded[name]} unmountOnExit>
          <Folders path={child} depth={depth + 1} load={load} control={control} />
        </Collapse>
      </Box>
    );
  });
}

export function ChooseFoldersDialog({ drive, onClose }: { drive: DriveInfo; onClose: () => void }) {
  const { t } = useTranslation();
  const [excluded, setExcluded] = useState<string[] | null>(null);
  const [children, setChildren] = useState<Record<string, string[]>>({});
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    invoke<string[]>("get_excluded_folders", { driveId: drive.id })
      .then(setExcluded, (error) => setError(String(error)));
  }, [drive.id]);

  const load = useCallback(async (path: string) => {
    const names = await invoke<string[]>("list_cloud_folders", { driveId: drive.id, path, wholeAccount: false });
    setChildren((old) => ({ ...old, [path]: names }));
    return names;
  }, [drive.id]);

  const handleSave = async () => {
    setSaving(true);
    try {
      await invoke("set_excluded_folders", { driveId: drive.id, folders: excluded });
      onClose();
    } catch (error) {
      setError(String(error));
      setSaving(false);
    }
  };

  return (
    <Dialog open onClose={onClose} maxWidth="sm" fullWidth>
      <DialogTitle>{t("settings.chooseFolders")}</DialogTitle>
      <DialogContent>
        <Typography variant="body2" color="text.secondary" sx={{ mb: 2 }}>
          {t("settings.chooseFoldersDescription")}
        </Typography>
        {excluded && (
          <Folders
            path=""
            depth={0}
            load={load}
            control={(path, name) => {
              const state = folderState(excluded, path);
              return (
                <Checkbox
                  size="small"
                  checked={state === "synced"}
                  indeterminate={state === "partly"}
                  onChange={() => setExcluded(toggleFolder(excluded, children, path))}
                  slotProps={{ input: { "aria-label": name } }}
                />
              );
            }}
          />
        )}
      </DialogContent>
      {error && <Alert severity="error" sx={{ mx: 3, mt: 1 }}>{error}</Alert>}
      <DialogActions>
        <Button onClick={onClose}>{t("settings.cancel")}</Button>
        <Button variant="contained" onClick={handleSave} disabled={saving || !excluded}>
          {t("settings.save")}
        </Button>
      </DialogActions>
    </Dialog>
  );
}

export function SyncFolderDialog({ drive, onClose, onAdded }: {
  drive: DriveInfo;
  onClose: () => void;
  onAdded: () => void;
}) {
  const { t } = useTranslation();
  const [remotePath, setRemotePath] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [localPath, setLocalPath] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const load = useCallback(
    (path: string) => invoke<string[]>("list_cloud_folders", { driveId: drive.id, path, wholeAccount: true }),
    [drive.id],
  );

  const radio = (path: string, label: string) => (
    <Radio
      size="small"
      checked={remotePath === path}
      onChange={() => {
        setRemotePath(path);
        setName(label);
      }}
      slotProps={{ input: { "aria-label": label } }}
    />
  );

  const handleBrowse = async () => {
    const selected = await openDialog({ directory: true, multiple: false, title: t("addDrive.selectFolder") });
    if (selected) setLocalPath(selected);
  };

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    setSaving(true);
    setError(null);
    try {
      if (!(await invoke<boolean>("is_dir_empty", { path: localPath }))) {
        throw t("addDrive.folderNotEmpty");
      }
      await invoke("add_synced_folder", { driveId: drive.id, name, remotePath, localPath });
      onAdded();
    } catch (error) {
      setError(String(error));
      setSaving(false);
    }
  };

  return (
    <Dialog
      open
      onClose={saving ? undefined : onClose}
      maxWidth="sm"
      fullWidth
      slotProps={{ paper: { component: "form", onSubmit: handleSubmit } }}
    >
      <DialogTitle>{t("settings.syncAnotherFolder")}</DialogTitle>
      <DialogContent>
        <Typography variant="body2" color="text.secondary" sx={{ mb: 2 }}>
          {t("settings.syncAnotherFolderDescription")}
        </Typography>
        <Typography variant="body2">{t("settings.cloudFolder")}</Typography>
        <Box sx={{ maxHeight: 200, overflow: "auto", mb: 2 }}>
          <Box sx={{ display: "flex", alignItems: "center" }}>
            {radio("", t("settings.allFiles"))}
            <Typography variant="body2">{t("settings.allFiles")}</Typography>
          </Box>
          <Folders path="" depth={1} load={load} control={radio} />
        </Box>
        <FilledTextField
          fullWidth
          required
          autoComplete="off"
          variant="filled"
          label={t("addDrive.localPath")}
          value={localPath}
          onChange={(event) => setLocalPath(event.target.value)}
          sx={{ mb: 2 }}
          slotProps={{
            input: {
              endAdornment: (
                <InputAdornment position="end">
                  <Button size="small" onClick={handleBrowse}>{t("addDrive.browse")}</Button>
                </InputAdornment>
              ),
            },
          }}
        />
        <FilledTextField
          fullWidth
          required
          autoComplete="off"
          variant="filled"
          label={t("addDrive.localDriveName")}
          value={name}
          onChange={(event) => setName(event.target.value)}
        />
      </DialogContent>
      {error && <Alert severity="error" sx={{ mx: 3, mt: 1 }}>{error}</Alert>}
      <DialogActions>
        <Button onClick={onClose} disabled={saving}>{t("settings.cancel")}</Button>
        <Button type="submit" variant="contained" loading={saving} disabled={remotePath === null}>
          {t("settings.startSync")}
        </Button>
      </DialogActions>
    </Dialog>
  );
}
