import Link from "next/link";
import { cn } from "@/lib/utils";

const LINKS = [
  { key: "overview", href: "/gateway", label: "Overview" },
  { key: "deliveries", href: "/gateway/deliveries", label: "Deliveries" },
] as const;

/** Sub-navigation shared by the gateway overview and delivery pages. */
export function GatewayNav({ current }: { current: (typeof LINKS)[number]["key"] }) {
  return (
    <nav aria-label="Gateway" className="flex gap-1 border-b px-6">
      {LINKS.map((link) => (
        <Link
          key={link.key}
          href={link.href}
          aria-current={link.key === current ? "page" : undefined}
          className={cn(
            "-mb-px border-b-2 border-transparent px-2 py-2 text-[13px] text-muted-foreground hover:text-foreground",
            link.key === current && "border-primary font-medium text-foreground",
          )}
        >
          {link.label}
        </Link>
      ))}
    </nav>
  );
}
