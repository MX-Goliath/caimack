// SPDX-License-Identifier: AGPL-3.0-only
import { useMemo, useSyncExternalStore } from "react";
import { isCatalogRedirect } from "@/lib/searchNavigation";

const navigationEvent = "caimack:navigate";

export function installNavigation() {
  const initial = new URL(location.href);
  if (moveCatalogToSearch(initial)) history.replaceState(history.state, "", initial);

  window.addEventListener("keydown", (event) => {
    if (event.defaultPrevented || !event.altKey || event.ctrlKey || event.shiftKey || event.metaKey)
      return;
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    history.go(event.key === "ArrowLeft" ? -1 : 1);
  });

  for (const method of ["pushState", "replaceState"] as const) {
    const change = history[method].bind(history);
    history[method] = (data: unknown, unused: string, url?: string | URL | null) => {
      change(data, unused, url);
      window.dispatchEvent(new Event(navigationEvent));
    };
  }
}

function moveCatalogToSearch(url: URL) {
  const tab = url.pathname.slice(1);
  if (!isCatalogRedirect(tab)) return false;
  url.pathname = "/search";
  url.searchParams.set("tab", tab);
  return true;
}

function subscribe(onChange: () => void) {
  window.addEventListener(navigationEvent, onChange);
  window.addEventListener("popstate", onChange);
  return () => {
    window.removeEventListener(navigationEvent, onChange);
    window.removeEventListener("popstate", onChange);
  };
}

export function usePathname() {
  return useSyncExternalStore(subscribe, () => location.pathname);
}

export function useSearchParams() {
  const search = useSyncExternalStore(subscribe, () => location.search);
  return useMemo(() => new URLSearchParams(search), [search]);
}

export function useParams<T = Record<string, string>>(): T {
  const pathname = usePathname();
  return useMemo(() => {
    const [, route, raw = ""] = pathname.split("/");
    let value = raw;
    try {
      value = decodeURIComponent(raw);
    } catch {}
    const key = route === "mixes" ? "kind" : route === "invite" ? "token" : "id";
    return { [key]: value } as T;
  }, [pathname]);
}

export function navigate(href: string, replace = false, scroll = true) {
  const url = new URL(href, location.href);
  if (url.origin !== location.origin) return;
  moveCatalogToSearch(url);
  if (url.href === location.href) return;
  // The shared scroll hook restores the destination after the route has rendered.
  const state = scroll ? null : { caimackScrollTop: document.getElementById("content")?.scrollTop };
  history[replace ? "replaceState" : "pushState"](state, "", url);
}

const router = {
  push: (href: string, options?: { scroll?: boolean }) => navigate(href, false, options?.scroll),
  replace: (href: string, options?: { scroll?: boolean }) => navigate(href, true, options?.scroll),
};

export function useRouter() {
  return router;
}

export function notFound(): never {
  throw new Error("Page not found");
}
