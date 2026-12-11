import { getCurrentWindow } from "@tauri-apps/api/window";
import { useEffect } from "react";

export function useWindowFocus(onFocus: () => void, onError: (message: string) => void, enabled = true) {
  useEffect(() => {
    if (!enabled) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    getCurrentWindow().onFocusChanged(({ payload }) => {
      if (payload && !disposed) onFocus();
    }).then((stop) => {
      if (disposed) stop();
      else unlisten = stop;
    }).catch((error) => {
      console.error("Failed to listen for window focus:", error);
      if (!disposed) onError(String(error));
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [enabled, onFocus, onError]);
}
