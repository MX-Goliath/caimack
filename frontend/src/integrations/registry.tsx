// SPDX-License-Identifier: AGPL-3.0-only

"use client";

import dynamic from "next/dynamic";
import type { ComponentType } from "react";
import { useAuth } from "@/contexts/AuthContext";
import { isDesktop } from "@/desktop/runtime";

interface Integration {
  id: string;
  Settings: ComponentType;
  DesktopSettings?: ComponentType;
  Runtime?: ComponentType;
}

const integrations: readonly Integration[] = [
  {
    id: "yandex",
    Settings: dynamic(() =>
      import("./yandex/Settings").then((module) => module.YandexMusicSettings),
    ),
  },
  {
    id: "vk",
    Settings: dynamic(() => import("./vk/Settings").then((module) => module.VkMusicSettings)),
    DesktopSettings: dynamic(() =>
      import("./vk/Settings").then((module) => module.VkDesktopSettings),
    ),
    Runtime: dynamic(() =>
      import("./vk/MusicBrowserRuntime").then((module) => module.MusicBrowserRuntime),
    ),
  },
];

export function availableIntegrations(
  isAdmin: boolean,
  enabled: readonly string[] | undefined,
  desktop: boolean,
) {
  if (!isAdmin) return [];
  return integrations
    .filter(({ id }) => enabled?.includes(id))
    .map((entry): Integration =>
      desktop && entry.DesktopSettings ? { id: entry.id, Settings: entry.DesktopSettings } : entry,
    );
}

export function useAvailableIntegrations() {
  const { isAdmin, config } = useAuth();
  return availableIntegrations(isAdmin, config?.integrations, isDesktop);
}

export function IntegrationRuntime() {
  return useAvailableIntegrations().map(({ id, Runtime }) =>
    Runtime ? <Runtime key={id} /> : null,
  );
}
