// SPDX-License-Identifier: GPL-2.0-only
using System.Text.Json;

namespace NekoDrop.Service;

public sealed partial class Supervisor
{
    internal static List<string> RolloutSelfTest()
    {
        var failures = new List<string>();
        void Check(bool ok, string why) { if (!ok) failures.Add("concurrent rollout: " + why); }
        const string mt7921Id = @"PCI\VEN_14C3&DEV_7961&SUBSYS_46801A3B&REV_00\TEST";
        const string wcn7850Id = @"PCI\VEN_17CB&DEV_1107&SUBSYS_E0E617AA&REV_01\TEST";
        Card.Info CardFor(string instance)
        {
            var profile = CardCatalog.MatchActive(instance)!;
            return new(instance, profile.HardwareId, "vendor", "vendor.inf", profile, profile.VendorName, Started: true);
        }
        Card.Info ManualCardFor(string instance, string model)
        {
            var profile = CardCatalog.ManualProfile(instance, model)!;
            return new(instance, profile.HardwareId, "vendor", "vendor.inf", profile, profile.VendorName, Started: true);
        }
        foreach (var id in new[] { mt7921Id, wcn7850Id })
        {
            foreach (var raw in new[] { "{}", "{\"Mode\":\"Concurrent\",\"KeepWindowsMac\":false,\"IdleSeconds\":47}",
                "{\"Mode\":\"Concurrent\",\"concurrentOptInCards\":null}" })
            {
                var cfg = JsonSerializer.Deserialize<ServiceConfig>(raw)!;
                bool keepMac = cfg.KeepWindowsMac;
                int idle = cfg.IdleSeconds;
                var saved = new List<string>();
                var s = new Supervisor(cfg, new KnownNetworks(), c => saved.Add(JsonSerializer.Serialize(c)), _ => { });
                s.SetCard(CardFor(id));
                Check(cfg.Mode == NetMode.OnDemand && s.EffectiveMode() == NetMode.OnDemand && !cfg.ConcurrentAllowed(id),
                    $"{id}: fresh and legacy Concurrent settings stay on demand before an explicit selection");
                Check(cfg.KeepWindowsMac == keepMac && cfg.IdleSeconds == idle,
                    $"{id}: migration preserves unrelated preferences");
                Check(saved.Count == 1 && JsonSerializer.Deserialize<ServiceConfig>(saved[0])!.Mode == NetMode.OnDemand,
                    $"{id}: the on-demand migration is saved");
                // Run the actual mode command while paused to avoid hardware work.
                cfg.PausedAfterQuit = true;
                s.SetMode(NetMode.Concurrent);
                Check(cfg.ConcurrentOptInCards.Count == 1 && cfg.Mode == NetMode.Concurrent && s.EffectiveMode() == NetMode.Concurrent,
                    $"{id}: the normal mode selection explicitly enables this board");
                var enabled = JsonSerializer.Deserialize<ServiceConfig>(saved[^1])!;
                Check(enabled.ConcurrentAllowed(id.ToLowerInvariant()) && !enabled.ApplyCardModeDefault(id)
                    && enabled.Mode == NetMode.Concurrent, $"{id}: explicit opt-in survives persisted reload");
                s.SetMode(NetMode.OnDemand);
                Check(cfg.ConcurrentOptInCards.Count == 0 && cfg.Mode == NetMode.OnDemand && s.EffectiveMode() == NetMode.OnDemand,
                    $"{id}: explicit disable clears the opt-in");
                var disabled = JsonSerializer.Deserialize<ServiceConfig>(saved[^1])!;
                Check(!disabled.ConcurrentAllowed(id) && disabled.Mode == NetMode.OnDemand,
                    $"{id}: disabled mode and opt-in state survive reload");
                disabled.Mode = NetMode.Concurrent;
                Check(disabled.ApplyCardModeDefault(id), $"{id}: a later inherited Concurrent default cannot re-enable the board");
                s.SetMode(NetMode.Concurrent);
                s.SetMode(NetMode.Off);
                Check(cfg.Mode == NetMode.Off && cfg.ConcurrentOptInCards.Count == 0,
                    $"{id}: Off is preserved and also revokes the opt-in");
            }
        }
        foreach (var other in new[] { @"PCI\VEN_8086&DEV_2723", @"PCI\VEN_14C3&DEV_7922",
            @"PCI\VEN_14C3&DEV_7961&SUBSYS_46801A3B&REV_01", @"PCI\VEN_14C3&DEV_7961&SUBSYS_46821A3B&REV_00",
            @"PCI\VEN_14C3&DEV_0608",
            @"PCI\VEN_17CB&DEV_1107&SUBSYS_E0F7105B&REV_01",
            @"PCI\VEN_17CB&DEV_1107&SUBSYS_80001EAC&REV_01" })
        {
            var cfg = new ServiceConfig();
            var s = new Supervisor(cfg, new KnownNetworks(), _ => { }, _ => { });
            var card = CardFor(other);
            s.SetCard(card);
            Check(cfg.Mode == NetMode.Concurrent && s.EffectiveMode() == CardCatalog.EffectiveMode(NetMode.Concurrent, card.Profile.Capabilities)
                && cfg.ConcurrentOptInCards.Count == 0, $"{other}: other boards keep their original default and capability behavior");
        }
        foreach (var other in new[] { @"PCI\VEN_14C3&DEV_7961", mt7921Id.Replace("REV_00", "REV_000"),
            mt7921Id.Replace("46801A3B", "46821A3B"), mt7921Id.Replace("REV_00", "REV_01"),
            @"PCI\VEN_17CB&DEV_1107", @"PCI\VEN_17CB&DEV_1107&SUBSYS_E0F7105B&REV_01",
            @"PCI\VEN_17CB&DEV_1107&SUBSYS_80001EAC&REV_01",
            wcn7850Id.Replace("E0E617AA", "E0E717AA"), wcn7850Id.Replace("E0E617AA", "E0E617AA0") })
        {
            var cfg = new ServiceConfig();
            Check(!cfg.ApplyCardModeDefault(other) && !cfg.RecordModeChoice(other, NetMode.Concurrent)
                && cfg.ConcurrentOptInCards.Count == 0, $"{other}: incomplete and near-miss IDs are unaffected");
        }
        var originalManual = Card.Manual;
        try
        {
            foreach (var (id, otherId, model) in new[]
            {
                (mt7921Id, @"PCI\VEN_14C3&DEV_7922\OTHER", "mt7922"),
                (wcn7850Id, @"PCI\VEN_17CB&DEV_1107&SUBSYS_E0F7105B&REV_01\OTHER", "wcn7850"),
            })
            {
                var cfg = new ServiceConfig { PausedAfterQuit = true };
                var saved = new List<string>();
                var s = new Supervisor(cfg, new KnownNetworks(), c => saved.Add(JsonSerializer.Serialize(c)), _ => { });
                s.SetCard(CardFor(otherId));
                Check(s.SetManualCard(id, model, () => ManualCardFor(id, model)) == "",
                    $"{model}: manual card selection succeeds while paused");
                Check(s._activeInstanceId == id && cfg.Mode == NetMode.OnDemand && s.EffectiveMode() == NetMode.OnDemand,
                    $"{model}: manual selection updates the target identity and applies its default before launch");
                var migrated = JsonSerializer.Deserialize<ServiceConfig>(saved[^1])!;
                Check(migrated.ManualCard == id && migrated.ManualModel == model &&
                      migrated.Mode == NetMode.OnDemand && migrated.ConcurrentOptInCards.Count == 0,
                    $"{model}: manual selection persists the migrated mode with the chosen card");
                Check(saved.Count == 1, $"{model}: manual selection and its mode migration are saved together");
                var legacyRestart = new Supervisor(migrated, new KnownNetworks(), _ => { }, _ => { });
                legacyRestart.SetCard(ManualCardFor(id, model));
                Check(legacyRestart.EffectiveMode() == NetMode.OnDemand,
                    $"{model}: the unapproved manual selection remains on demand after restart");
                s.SetMode(NetMode.Concurrent);
                Check(cfg.ConcurrentAllowed(id) && cfg.ConcurrentOptInCards.SetEquals([CardCatalog.ConcurrentOptInKey(id)!]),
                    $"{model}: a mode selection after a paused card change records only the target board");
                var enabled = JsonSerializer.Deserialize<ServiceConfig>(saved[^1])!;
                var restarted = new Supervisor(enabled, new KnownNetworks(), _ => { }, _ => { });
                restarted.SetCard(ManualCardFor(id, model));
                Check(enabled.ManualCard == id && restarted.EffectiveMode() == NetMode.Concurrent
                    && ShouldResumeAfterQuit(restarted.EffectiveMode(), wake: false),
                    $"{model}: the persisted manual selection and opt-in allow Concurrent after restart and unpause");
                s.SetManualCard(otherId, model, () => ManualCardFor(otherId, model));
                s.SetMode(NetMode.OnDemand);
                Check(s._activeInstanceId == otherId && cfg.ConcurrentAllowed(id),
                    $"{model}: a mode selection on another card preserves the previous board's opt-in");
                s.SetManualCard(id, model, () => ManualCardFor(id, model));
                s.SetMode(NetMode.Concurrent);
                s.SetManualCard(id, model, () => null);
                s.SetMode(NetMode.Off);
                Check(s._activeInstanceId == "" && s._cardLabel == "" && cfg.ConcurrentAllowed(id),
                    $"{model}: a missing manual card clears stale identity and cannot revoke the previous board's opt-in");
                s.SetManualCard(id, model, () => ManualCardFor(id, model));
                s.SetMode(NetMode.OnDemand);
                Check(!cfg.ConcurrentAllowed(id), $"{model}: disabling the selected target still revokes its own opt-in");
            }
        }
        finally { Card.Manual = originalManual; }
        return failures;
    }
}
