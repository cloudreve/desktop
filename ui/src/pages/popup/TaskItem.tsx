import {
  Box,
  LinearProgress,
  Link,
  ListItem,
  ListItemIcon,
  ListItemText,
  Typography,
  Button,
} from "@mui/material";
import {
  CheckCircle as CheckCircleIcon,
  Error as ErrorIcon,
  CloudUpload as UploadIcon,
  CloudDownload as DownloadIcon,
  Sync as SyncIcon,
  Delete as DeleteIcon,
  CloudOff as CloudOffIcon,
} from "@mui/icons-material";
import { invoke } from "@tauri-apps/api/core";
import TimeAgo from "react-timeago";
import { useTranslation } from "react-i18next";
import type { TaskWithProgress, TaskRecord } from "./types";
import { formatBytes, getFileName, getParentFolderName } from "./utils";
import FileIcon from "./FileIcon";
import { isMacOS } from "../../utils/platform";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useState } from "react";

interface TaskItemProps {
  task: TaskWithProgress | TaskRecord;
  isActive?: boolean;
  conflictIds?: string[];
}

export default function TaskItem({ task, isActive = false, conflictIds = [] }: TaskItemProps) {
  const { t } = useTranslation();
  const activeTask = task as TaskWithProgress;
  const liveProgress = activeTask.live_progress;
  const progress = liveProgress?.progress ?? task.progress;
  const isUpload = task.task_type === "upload";
  const fileName = getFileName(task.local_path);
  const parentFolderName = getParentFolderName(task.local_path);
  const deletedLabel = {
    delete: t("popup.deleted", "Deleted"),
    remove_from_cloud: t("popup.removedFromCloud", "Removed from Cloudreve, kept on this device"),
  }[task.task_type];
  const isFailed = task.status === "Failed" || (isMacOS && task.status === "Cancelled");
  const [actionError, setActionError] = useState<string | null>(null);

  const timeAgoFormatter = (
    value: number,
    unit: string,
    suffix: string
  ): string => {
    if (unit === "second") {
      return t("timeAgo.justNow", "Just now");
    }
    const unitKey = value === 1 ? unit : `${unit}s`;
    return t(`timeAgo.${unitKey}${suffix === "ago" ? "Ago" : "FromNow"}`, `${value} ${unitKey} ${suffix}`, { value });
  };

  const handleShowInExplorer = async (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    try {
      if (isMacOS) {
        await invoke("reveal_provider_item", { driveId: task.drive_id, itemId: task.custom_state?.item_id });
      } else {
        // A deleted file is gone, so show the folder it was in
        const path = task.task_type === "delete"
          ? task.local_path.replace(/[/\\][^/\\]*$/, "")
          : task.local_path;
        await invoke("show_file_in_explorer", { path });
      }
    } catch (error) { setActionError(String(error)); }
  };
  const resolveConflict = async () => {
    try {
      await invoke("show_conflicts_window");
      await getCurrentWindow().close();
    } catch (error) { setActionError(String(error)); }
  };

  const getStatusBadge = () => {
    if (isActive) {
      if (isMacOS && !["upload", "download"].includes(task.task_type)) return <SyncIcon sx={{ fontSize: 14 }} color="primary" />;
      return isUpload ? (
        <UploadIcon sx={{ fontSize: 14 }} color="primary" />
      ) : (
        <DownloadIcon sx={{ fontSize: 14 }} color="primary" />
      );
    }
    switch (task.status) {
      case "Completed":
        if (deletedLabel) {
          return task.task_type === "delete"
            ? <DeleteIcon sx={{ fontSize: 14 }} color="action" />
            : <CloudOffIcon sx={{ fontSize: 14 }} color="action" />;
        }
        return <CheckCircleIcon sx={{ fontSize: 14 }} color="success" />;
      case "Failed":
      case "Cancelled":
        return <ErrorIcon sx={{ fontSize: 14 }} color="error" />;
      default:
        return null;
    }
  };

  const getSecondaryText = () => {
    if (isMacOS && task.status === "Completed" && !deletedLabel) return t(`macOS.activity.${task.task_type}`);
    if (isMacOS && isActive && task.status === "Pending") return t("popup.waiting");
    if (isActive && liveProgress) {
      const processed = formatBytes(liveProgress.processed_bytes ?? 0);
      const total = formatBytes(liveProgress.total_bytes ?? 0);
      const speed = formatBytes(liveProgress.speed_bytes_per_sec);
      return `${processed} / ${total} - ${speed}/s`;
    }
    if (isActive) {
      return task.status === "Pending"
        ? t("popup.waiting", "Waiting...")
        : t("popup.processing", "Processing...");
    }
    return null;
  };

  const statusBadge = getStatusBadge();
  const secondaryText = getSecondaryText();

  return (
    <ListItem
      sx={{
        px: 2,
        py: 1,
        "&:hover": {
          bgcolor: "action.hover",
        },
      }}
    >
      <ListItemIcon sx={{ minWidth: 40 }}>
        <Box sx={{ position: "relative", width: 28, height: 28 }}>
          <FileIcon path={task.local_path} size={28} />
          {statusBadge && (
            <Box
              sx={{
                position: "absolute",
                bottom: -4,
                right: -4,
                bgcolor: "background.paper",
                borderRadius: "50%",
                display: "flex",
                alignItems: "center",
                justifyContent: "center",
                width: 18,
                height: 18,
              }}
            >
              {statusBadge}
            </Box>
          )}
        </Box>
      </ListItemIcon>
      <ListItemText
        primary={
          <Typography variant="body2" noWrap sx={{ fontWeight: 500 }}>
            {fileName}
          </Typography>
        }
        secondary={
          <Box>
            {actionError && <Typography variant="caption" color="error">{actionError}</Typography>}
            {isFailed && task.error ? (
              <Typography variant="caption" color="error" component="span">
                {task.error}
              </Typography>
            ) : (
              <Typography variant="caption" color="text.secondary" component="span">
                {deletedLabel && `${deletedLabel} · `}
                {secondaryText ?? (
                  <TimeAgo
                    date={task.updated_at * 1000}
                    formatter={timeAgoFormatter}
                  />
                )}
              </Typography>
            )}
            {isMacOS && task.custom_state?.conflict_id && conflictIds.includes(task.custom_state.conflict_id) && (
              <Button size="small" onClick={resolveConflict}>{t("macOS.conflicts.resolve")}</Button>
            )}
            {!isActive && (!isMacOS || (task.custom_state?.item_id && !deletedLabel)) && (
              <>
                <Typography variant="caption" color="text.secondary" component="span">
                  {" · "}
                </Typography>
                <Link
                  component="button"
                  variant="caption"
                  color="text.secondary"
                  onClick={handleShowInExplorer}
                  underline="always"
                  sx={{
                  }}
                >
                  {isMacOS ? t("macOS.openFinder") : parentFolderName}
                </Link>
              </>
            )}
            {isActive && (
              <LinearProgress
                variant={isMacOS && task.total_bytes === 0 ? "indeterminate" : "determinate"}
                value={progress * 100}
                sx={{ mt: 0.5, height: 4, borderRadius: 2 }}
              />
            )}
          </Box>
        }
      />
    </ListItem>
  );
}
