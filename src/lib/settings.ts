export type Settings = {
	version: string;
	language: string;
	brightness: number;
	sleep_timeout_minutes: number;
	sleep_when_computer_locked: boolean;
	rotation: number;
	background: boolean;
	free_memory_when_hidden: boolean;
	autolaunch: boolean;
	updatecheck: boolean;
	statistics: boolean;
	separatewine: boolean;
	developer: boolean;
	disableelgato: boolean;
};

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { type Writable, writable } from "svelte/store";
import { locale } from "./i18n.ts";

export const settings: Writable<Settings | null> = writable(null);
(async () => settings.set(await invoke("get_settings")))();
// The backend changes settings itself in some cases, such as when a plugin changes the device brightness.
listen("settings", ({ payload }: { payload: Settings }) => settings.set(payload));
export const localisations: Writable<{ [plugin: string]: any } | null> = writable(null);
settings.subscribe(async (value) => {
	if (value) {
		await invoke("set_settings", { settings: value });
		locale.set(value.language);
		localisations.set(await invoke("get_localisations", { locale: value.language }));
	}
});
