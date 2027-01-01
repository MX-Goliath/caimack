// SPDX-License-Identifier: AGPL-3.0-only

"use client";

import { useQuery } from "@tanstack/react-query";
import { useEffect, useRef } from "react";
import { useDesktopOfflinePlayback } from "@/desktop/api";
import { request } from "./http";
import { useInvalidate } from "./useInvalidate";

// Local mirrors publish their own refresh when a snapshot has been accepted.
// For live views, compare the small revision token instead of reloading lists
// on every tick. React Query suspends polling while the window is hidden.
export function useCatalogRefresh(userId?: string) {
  const local = useDesktopOfflinePlayback();
  const invalidate = useInvalidate();
  const { data: revision } = useQuery({
    queryKey: ["catalogRevision", userId],
    enabled: !!userId && !local,
    queryFn: async ({ signal }) =>
      (await request<{ catalogRevision: string }>("/sync/status", { signal })).catalogRevision,
    refetchInterval: 15_000,
    refetchOnWindowFocus: "always",
    meta: { handlesError: true },
  });
  const previous = useRef<string | undefined>(undefined);
  useEffect(() => {
    if (previous.current && revision && previous.current !== revision) {
      invalidate("library", "playlists", "favorites", "history");
    }
    previous.current = revision;
  }, [invalidate, revision]);
}
