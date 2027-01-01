"use client";

/**
 * The AgentOS logo in the color of the operator's dragon (`mascotColor`),
 * and in the official gray when none is chosen or the server cannot say.
 * The drawing is the one for small sizes, with a wider gap.
 */
import { useMascot } from "@/lib/api/hooks";

/** Left and right half. `onyx` is the official gray. */
export const LOGO_COLORS: Record<string, readonly [string, string]> = {
  green: ["#2fb98f", "#1f7c60"],
  cyan: ["#36bed6", "#247f8f"],
  blue: ["#5494f5", "#3863a4"],
  violet: ["#9e7af5", "#6a52a4"],
  pink: ["#ec70b0", "#9e4b76"],
  red: ["#e85c56", "#9e4440"],
  gold: ["#ecb23e", "#9e772a"],
  onyx: ["#b9bbc3", "#6d7079"],
  obsidian: ["#868c9e", "#a73a46"],
  midnight: ["#869cd8", "#684ec4"],
  shadow: ["#9c86be", "#30847c"],
};

const LEFT =
  "M7.5 3.2A5.5 5.5 0 0 0 2 8.7L2 55.3A5.5 5.5 0 0 0 7.5 60.8L15.18 60.8A0.6 0.6 0 0 0 15.72 60.47L21.03 49.84A0.6 0.6 0 0 0 20.49 48.97L16.2 48.97A2 2 0 0 1 14.2 46.97L14.2 17.03A2 2 0 0 1 16.2 15.03L32.66 15.03A0.6 0.6 0 0 0 33.2 14.7L38.52 4.07A0.6 0.6 0 0 0 37.98 3.2Z";
const RIGHT =
  "M56.5 60.8A5.5 5.5 0 0 0 62 55.3L62 8.7A5.5 5.5 0 0 0 56.5 3.2L48.82 3.2A0.6 0.6 0 0 0 48.28 3.53L42.97 14.16A0.6 0.6 0 0 0 43.51 15.03L47.8 15.03A2 2 0 0 1 49.8 17.03L49.8 46.97A2 2 0 0 1 47.8 48.97L31.34 48.97A0.6 0.6 0 0 0 30.8 49.3L25.48 59.93A0.6 0.6 0 0 0 26.02 60.8Z";

function useLogoColors(): readonly [string, string] {
  const color = useMascot().data?.color;
  return (color && LOGO_COLORS[color]) || LOGO_COLORS.onyx;
}

export function Logo({ className }: { className?: string }) {
  const [left, right] = useLogoColors();
  return (
    <svg viewBox="0 0 64 64" className={className} aria-hidden>
      <path fill={left} d={LEFT} />
      <path fill={right} d={RIGHT} />
    </svg>
  );
}

/**
 * The icon of the browser tab. React moves the link into the head and
 * changes it there. `public/favicon.ico` is for browsers without SVG icons;
 * it is not in `app/`, where Next.js would add a second link that wins.
 */
export function TabIcon() {
  const [left, right] = useLogoColors();
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="13" fill="#0b0a10"/>` +
    `<g transform="translate(6.4 6.4) scale(.8)"><path fill="${left}" d="${LEFT}"/><path fill="${right}" d="${RIGHT}"/></g></svg>`;
  return <link rel="icon" type="image/svg+xml" href={`data:image/svg+xml,${encodeURIComponent(svg)}`} />;
}
