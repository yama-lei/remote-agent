// A filterable list. In the terminal it is a custom component; other front ends
// (RPC) get pi's plain selector.

import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import { fuzzyFilter, Input, Key, matchesKey, truncateToWidth } from "@earendil-works/pi-tui";

export interface Item<T> {
	label: string;
	detail?: string;
	value: T;
	/** Only listed while the filter starts with a dot. */
	hidden?: boolean;
	/** Listed whatever the filter says, above the matches. */
	pinned?: boolean;
}

export interface PickOptions<T> {
	/** Backspace on an empty filter, or ←. */
	back?: T;
	/** An extra first row for what was typed, such as a path to go to. */
	typed?: (filter: string) => Item<T> | undefined;
}

const ROWS = 12;

export async function pick<T>(
	ctx: ExtensionContext,
	title: string,
	items: Item<T>[],
	options: PickOptions<T> = {},
): Promise<T | undefined> {
	if (ctx.mode !== "tui") {
		const shown = items.filter((i) => !i.hidden);
		const labels = shown.map((i, n) => `${n + 1}. ${i.label}${i.detail ? `  ${i.detail}` : ""}`);
		const chosen = await ctx.ui.select(title, labels);
		return chosen === undefined ? undefined : shown[labels.indexOf(chosen)]?.value;
	}

	return ctx.ui.custom<T | undefined>((tui, theme, _keys, done) => {
		const input = new Input();
		let at = 0;

		const matches = (): Item<T>[] => {
			const filter = input.getValue();
			const typed = options.typed?.(filter);
			if (typed) return [typed];
			const pool = items.filter((i) => !i.pinned && (!i.hidden || filter.startsWith(".")));
			const found = filter ? fuzzyFilter(pool, filter, (i) => i.label) : pool;
			// With a filter, Enter should take the best match, not a pinned row.
			const pinned = items.filter((i) => i.pinned);
			return filter ? found : [...pinned, ...found];
		};

		return {
			get focused() {
				return input.focused;
			},
			set focused(value: boolean) {
				input.focused = value;
			},
			invalidate() {
				input.invalidate();
			},
			render(width: number): string[] {
				const list = matches();
				at = Math.min(at, Math.max(0, list.length - 1));
				const from = Math.max(0, Math.min(at - Math.floor(ROWS / 2), list.length - ROWS));
				const lines = [theme.fg("warning", "─".repeat(width)), theme.fg("accent", theme.bold(title))];
				lines.push(...input.render(width));
				for (let i = from; i < Math.min(list.length, from + ROWS); i++) {
					const item = list[i];
					const mark = i === at ? theme.fg("accent", "→ ") : "  ";
					const label = i === at ? theme.fg("accent", item.label) : item.label;
					const detail = item.detail ? `  ${theme.fg("dim", item.detail)}` : "";
					lines.push(mark + label + detail);
				}
				if (list.length === 0) lines.push(theme.fg("dim", "  nothing matches"));
				const more = list.length > ROWS ? `${at + 1}/${list.length} · ` : "";
				const back = options.back === undefined ? "" : " · ← up";
				lines.push(theme.fg("dim", `${more}↑↓ move · enter choose${back} · esc cancel`));
				return lines.map((line) => truncateToWidth(line, width));
			},
			handleInput(data: string) {
				const list = matches();
				if (matchesKey(data, Key.escape) || matchesKey(data, Key.ctrl("c"))) return done(undefined);
				if (matchesKey(data, Key.up)) at = (at - 1 + list.length) % Math.max(1, list.length);
				else if (matchesKey(data, Key.down)) at = (at + 1) % Math.max(1, list.length);
				else if (matchesKey(data, Key.enter)) {
					if (list[at]) return done(list[at].value);
				} else if (
					options.back !== undefined &&
					!input.getValue() &&
					(matchesKey(data, Key.backspace) || matchesKey(data, Key.left))
				) {
					return done(options.back);
				} else {
					const before = input.getValue();
					input.handleInput(data);
					if (input.getValue() !== before) at = 0;
				}
				tui.requestRender();
			},
		};
	});
}
