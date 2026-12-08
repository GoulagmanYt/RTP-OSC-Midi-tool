import { lazy, useEffect } from "react";
import { BrowserRouter, Routes, Route, Navigate } from "react-router-dom";
import { BridgeProvider, useBridgeCore } from "./providers/BridgeProvider";
import { Shell } from "./components/layout/Shell";
import { WindowControls } from "./components/layout/WindowControls";
import { Toaster } from "sonner";
import { applyTheme } from "./themes";
import { Button } from "./components/ui/Button";
import { AppErrorBoundary } from "./components/AppErrorBoundary";
import { useI18n } from "./providers/LanguageProvider";
import { isDeveloperMode } from "./developer-mode";
import { LoadingState } from "./components/ui/LoadingState";

const Dashboard = lazy(() => import("./pages/Dashboard"));
const AudioPage = lazy(() => import("./pages/AudioPage"));
const LogsPage = lazy(() => import("./pages/LogsPage"));
const RoutingPage = lazy(() => import("./pages/RoutingPage"));
const OscPage = lazy(() => import("./pages/OscPage"));
const RtpPage = lazy(() => import("./pages/RtpPage"));
const SettingsPage = lazy(() => import("./pages/SettingsPage"));

function RecoveryScreen({ message }: { message: string }) {
  const { t } = useI18n();

  return (
    <main className="relative flex min-h-screen items-center justify-center bg-background p-8 text-foreground">
      <div
        data-tauri-drag-region
        className="fixed inset-x-0 top-0 z-10 flex h-10 items-center justify-end px-2"
      >
        <WindowControls />
      </div>
      <section className="w-full max-w-lg rounded-xl border bg-card p-8 shadow-sm" role="alert">
        <p className="text-xs font-semibold uppercase tracking-[0.18em] text-destructive">
          {t("recovery.eyebrow")}
        </p>
        <h1 className="mt-3 text-2xl font-semibold tracking-tight">{t("recovery.title")}</h1>
        <p className="mt-3 text-sm leading-6 text-muted-foreground">{t("recovery.description")}</p>
        <pre className="mt-5 max-h-32 overflow-auto rounded-md border bg-muted/40 p-3 text-xs whitespace-pre-wrap">
          {message}
        </pre>
        <Button className="mt-6" onClick={() => window.location.reload()}>
          {t("recovery.reload")}
        </Button>
      </section>
    </main>
  );
}

function AppContent() {
  const { config, initializationError, isLoading } = useBridgeCore();
  const { t } = useI18n();

  const themePalette = config?.ui.themePalette;
  const cornerRadius = config?.ui.cornerRadius;
  const accentColor = config?.ui.accentColor;
  const lightBackground = config?.ui.lightBackground;
  const darkBackground = config?.ui.darkBackground;

  useEffect(() => {
    if (themePalette === undefined && cornerRadius === undefined) return;
    const palette = themePalette || "system";
    const radius = cornerRadius ?? 12;
    return applyTheme(palette, radius, {
      accentColor,
      lightBackground,
      darkBackground,
    });
  }, [themePalette, cornerRadius, accentColor, lightBackground, darkBackground]);

  if (isLoading) {
    return <LoadingState />;
  }
  if (initializationError || !config) {
    return <RecoveryScreen message={initializationError || t("ui.configurationUnavailable")} />;
  }

  return (
    <Routes>
      <Route element={<Shell />}>
        <Route path="/" element={<Dashboard />} />
        <Route path="/routing" element={<RoutingPage />} />
        <Route path="/osc" element={<OscPage />} />
        <Route path="/rtp" element={<RtpPage />} />
        <Route path="/audio" element={<AudioPage />} />
        <Route path="/logs" element={isDeveloperMode(config) ? <LogsPage /> : <Navigate to="/" replace />} />
        <Route path="/settings" element={<SettingsPage />} />
        <Route path="*" element={<Navigate to="/" replace />} />
      </Route>
    </Routes>
  );
}

function App() {
  const { t } = useI18n();

  return (
    <AppErrorBoundary fallback={(error) => <RecoveryScreen message={error.message || t("recovery.unknown")} />}>
      <BrowserRouter>
        <BridgeProvider>
          <AppContent />
          <Toaster closeButton position="bottom-right" containerAriaLabel={t("ui.notifications")} toastOptions={{ closeButtonAriaLabel: t("ui.dismissNotification") }} />
        </BridgeProvider>
      </BrowserRouter>
    </AppErrorBoundary>
  );
}

export default App;
