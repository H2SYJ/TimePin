import {
  type LucideIcon,
  FolderOpen,
  MapPin,
  ScanEye,
  Puzzle,
  Settings as SettingsIcon,
} from 'lucide-react';
import { cn } from '@/lib/utils';
import { useAppStore } from '@/stores/app';
import { ThemeToggle } from '@/components/ThemeToggle';

type Page = 'library' | 'marks' | 'recognition' | 'plugins' | 'settings';

const navigation: Array<{ page: Page; label: string; icon: LucideIcon }> = [
  { page: 'library', label: '素材库', icon: FolderOpen },
  { page: 'marks', label: '时间轴', icon: MapPin },
  { page: 'recognition', label: '识别', icon: ScanEye },
  { page: 'plugins', label: '插件管理', icon: Puzzle },
];

const bottomNavigation: Array<{ page: Page; label: string; icon: LucideIcon }> = [
  { page: 'settings', label: '设置', icon: SettingsIcon },
];

function RailButton({
  item,
  active,
  badge,
  onPress,
}: {
  item: { page: Page; label: string; icon: LucideIcon };
  active: boolean;
  badge?: number;
  onPress: () => void;
}) {
  const Icon = item.icon;
  return (
    <button
      type="button"
      onClick={onPress}
      aria-current={active ? 'page' : undefined}
      title={item.label}
      className={cn(
        'group relative flex min-h-11 w-full items-center justify-start gap-3 px-3 rounded-xl transition-colors',
        active
          ? 'bg-primary/15 text-primary'
          : 'text-default-400 hover:bg-default-100 hover:text-foreground',
      )}
    >
      <Icon className="h-5 w-5" aria-hidden="true" />
      <span className="text-sm font-medium leading-none">{item.label}</span>
      {badge != null && badge > 0 && (
        <span className="absolute -right-0.5 -top-0.5 flex h-4 min-w-4 items-center justify-center rounded-full bg-primary px-1 text-[10px] font-semibold text-primary-foreground">
          {badge > 99 ? '99+' : badge}
        </span>
      )}
    </button>
  );
}

export function Sidebar() {
  const page = useAppStore((state) => state.page);
  const videos = useAppStore((state) => state.videos);
  const setPage = useAppStore((state) => state.setPage);
  const videoCount = videos.length;

  return (
    <aside className="flex h-full w-[152px] xl:w-[200px] shrink-0 flex-col items-center border-r border-divider bg-default-50/50 py-4">
      {/* Logo */}
      <div className="mb-6 flex items-center gap-2 text-xl font-bold"><img
        src="/logo.png"
        alt="TimePin"
        className="h-8 w-8 rounded-xl object-cover"
      />TimePin</div>

      {/* 主导航 */}
      <nav className="flex w-full flex-col items-center gap-1 px-2" aria-label="主导航">
        {navigation.map((item) => (
          <RailButton
            key={item.page}
            item={item}
            active={page === item.page}
            badge={item.page === 'library' ? videoCount : undefined}
            onPress={() => setPage(item.page)}
          />
        ))}
      </nav>

      {/* 底部：主题切换 + 设置 */}
      <div className="mt-auto flex flex-col items-center gap-1 w-full px-2">
        <ThemeToggle />
        {bottomNavigation.map((item) => (
          <RailButton
            key={item.page}
            item={item}
            active={page === item.page}
            onPress={() => setPage(item.page)}
          />
        ))}
      </div>
    </aside>
  );
}
