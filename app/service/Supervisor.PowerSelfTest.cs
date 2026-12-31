// SPDX-License-Identifier: GPL-2.0-only
using System.Diagnostics;

namespace NekoDrop.Service;

public sealed partial class Supervisor
{
    internal static List<string> PowerSelfTest()
    {
        var failures = new List<string>();
        void Check(bool ok, string why) { if (!ok) failures.Add("power: " + why); }
        Supervisor Create(Action<ServiceConfig>? persist = null) => new(
            new ServiceConfig { PausedAfterQuit = true }, new KnownNetworks(), persist ?? (_ => { }), _ => { })
        {
            _profile = CardCatalog.MatchActive(@"PCI\VEN_14C3&DEV_7961&SUBSYS_46801A3B&REV_00")!,
        };

        foreach (var (taken, verified) in new[] { (false, true), (true, true), (true, false) })
        {
            var s = Create();
            s._wanted = true;
            s._cardTakeAttempted = taken;
            s._radioCleanupVerified = verified;
            s._launchGate.Wait();
            try
            {
                var watch = Stopwatch.StartNew();
                Check(s.OnPowerEvent(IntPtr.Zero, PbtApmSuspend, IntPtr.Zero) == 0,
                    "native callback succeeds with the launch gate held");
                Check(watch.Elapsed < TimeSpan.FromSeconds(1), "suspend does not wait behind launch");
                Check(s._suspended && !s._wanted && s._wifiEpoch == 1 && s._launchGen == 1,
                    "launch is cancelled before gate acquisition");
                Check(s._cfg.CardOffBus == !verified, "driver hand-back alone does not need a DMA cleanup hold");
            }
            finally { s._launchGate.Release(); }
        }

        var idle = Create();
        idle.ResumeRadio(resume: false, taken: false, epoch: 0, network: null);
        Check(idle._wifiEpoch == 0 && idle.State == RadioState.Off,
            "native idle resume never enters Stop or driver restore");
        idle._wifiEpoch = 2;
        idle._wanted = true;
        idle.ResumeRadio(resume: false, taken: true, epoch: 0, network: null);
        Check(idle._wifiEpoch == 2 && idle._wanted,
            "a stale resume cannot stop a newer session");

        using var cleanRadio = Process.Start(new ProcessStartInfo(
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.System), "cmd.exe"),
            "/d /c set /p command= & exit /b 0")
        {
            UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true,
        })!;
        try
        {
            var polling = Create();
            polling._radio = cleanRadio;
            polling._radioCleanupVerified = false;
            polling._cardTakeAttempted = polling._wanted = true;
            polling._launchGate.Wait();
            var release = Task.Run(() =>
            {
                var wait = Stopwatch.StartNew();
                while (true)
                {
                    lock (polling._lock) if (polling._suspended) break;
                    if (wait.Elapsed > TimeSpan.FromSeconds(2)) break;
                    Thread.Yield();
                }
                Thread.Sleep(30);
                polling._launchGate.Release();
            });
            var watch = Stopwatch.StartNew();
            Check(polling.OnPowerEvent(IntPtr.Zero, PbtApmSuspend, IntPtr.Zero) == 0,
                "short normal polling lets the native callback finish");
            release.GetAwaiter().GetResult();
            Check(watch.Elapsed < TimeSpan.FromSeconds(2), "short polling and cleanup share a bounded budget");
            Check(cleanRadio.HasExited && polling._radioCleanupVerified && !polling._cfg.CardOffBus &&
                !polling._suspendRadioRetained && polling._resumeAfterSuspend && polling._launchGate.CurrentCount == 1,
                "short polling drains the radio and preserves automatic resume");
        }
        finally { if (!cleanRadio.HasExited) { cleanRadio.Kill(); cleanRadio.WaitForExit(3000); } }

        var throwing = Create();
        throwing.Changed += _ => throw new InvalidOperationException("state subscriber");
        Check(throwing.OnPowerEvent(IntPtr.Zero, PbtApmSuspend, IntPtr.Zero) == 0,
            "suspend subscriber exceptions stay inside the native callback");
        Check(throwing._holdFirmwareRetry && throwing._cfg.CardOffBus,
            "callback failure preserves recovery hold");
        Check(throwing._launchGate.CurrentCount == 1, "failure releases the launch gate");

        using (var failed = new ManualResetEventSlim())
        {
            var waking = Create(_ => failed.Set());
            waking._suspended = waking._cardTakeAttempted = true;
            using var registration = waking._wifiCancel.Token.Register(() => throw new InvalidOperationException("stop cancellation"));
            Check(waking.OnPowerEvent(IntPtr.Zero, PbtApmResumeAutomatic, IntPtr.Zero) == 0,
                "resume stop is dispatched outside the native callback");
            Check(failed.Wait(TimeSpan.FromSeconds(3)) && waking._cfg.CardOffBus,
                "resume Stop exceptions are caught and held");
        }

        // These are our own dummy children. No wireless processes or drivers are touched.
        Process Child() => Process.Start(new ProcessStartInfo(
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.System), "ping.exe"), "-n 30 127.0.0.1")
        {
            UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true,
        })!;
        using var radio = Child();
        using var awdl = Child();
        try
        {
            var s = Create();
            s._radio = radio;
            s._awdld = awdl;
            s._cardTakeAttempted = true;
            s._radioCleanupVerified = false;
            var watch = Stopwatch.StartNew();
            s.OnPowerEvent(IntPtr.Zero, PbtApmSuspend, IntPtr.Zero);
            Check(watch.Elapsed < TimeSpan.FromSeconds(3), "complete suspend has a bounded budget");
            Check(s._suspendRadioRetained && s._cfg.CardOffBus, "timeout retains the radio and recovery hold");
            Check(!s.KillDaemons(), "ordinary stop cannot kill a retained radio");
            s._suspended = false;
            s.ResumeRadio(resume: false, taken: true, epoch: s._wifiEpoch, network: null);
            Check(!radio.HasExited && !awdl.HasExited && ReferenceEquals(s._radio, radio) && ReferenceEquals(s._awdld, awdl),
                "resume keeps the DMA process and its AWDL pipe client together");
            Check(s.State == RadioState.Error, "failed cleanup never reports a successful hand-back");
        }
        finally
        {
            foreach (var child in new[] { radio, awdl })
                if (!child.HasExited) { child.Kill(true); child.WaitForExit(3000); }
        }
        using var exited = Process.Start(new ProcessStartInfo(
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.System), "cmd.exe"), "/d /c exit /b 0")
        {
            UseShellExecute = false, CreateNoWindow = true,
        })!;
        exited.WaitForExit(3000);
        var returning = Create();
        returning._radio = exited;
        returning._radioCleanupVerified = false;
        returning._cardTakeAttempted = true;
        returning._launchGate.Wait();
        try
        {
            Check(returning.KillDaemons(), "finished radio shutdown is clean before the driver hand-back completes");
            returning.OnPowerEvent(IntPtr.Zero, PbtApmSuspend, IntPtr.Zero);
            Check(returning._radioCleanupVerified && !returning._cfg.CardOffBus && !returning._suspendRadioRetained,
                "sleep during a clean hand-back does not persist a false hardware fault");
        }
        finally { returning._launchGate.Release(); }
        using var failedRadio = Process.Start(new ProcessStartInfo(
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.System), "cmd.exe"), "/d /c exit /b 7")
        {
            UseShellExecute = false, CreateNoWindow = true,
        })!;
        failedRadio.WaitForExit(3000);
        var dirty = Create();
        dirty._radio = failedRadio;
        dirty._radioCleanupVerified = false;
        Check(!dirty.KillDaemons() && dirty._radio is null && !dirty._radioCleanupVerified,
            "a failed process exit leaves cleanup unverified");
        Check(dirty.KillDaemons() && !dirty._radioCleanupVerified,
            "a later empty stop cannot verify the previous failed cleanup");
        dirty._launchGate.Wait();
        try
        {
            dirty.OnPowerEvent(IntPtr.Zero, PbtApmSuspend, IntPtr.Zero);
            Check(dirty._cfg.CardOffBus && dirty._holdFirmwareRetry,
                "suspend still protects failed cleanup after an empty stop");
        }
        finally { dirty._launchGate.Release(); }
        return failures;
    }
}
