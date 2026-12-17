export interface DriveInfo {
  id: string;
  name: string;
  instance_url: string;
  sync_path: string;
  icon_path?: string;
  raw_icon_path?: string;
  enabled: boolean;
  user_id: string;
  remote_path: string
  status: DriveStatus;
  capacity?: CapacitySummary;
  virtual_files: boolean;
  max_downloads: number;
}

export type DriveStatus = "active" | "event_push_lost" | "credential_expired" | "disconnected" | "system_managed" | "unavailable" | "needs_enablement";

export interface CapacitySummary {
  total: number;
  used: number;
  label: string;
}
