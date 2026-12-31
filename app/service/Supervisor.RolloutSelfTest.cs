// SPDX-License-Identifier: GPL-2.0-only
using System.Text.Json;

namespace NekoDrop.Service;

public sealed partial class Supervisor
{
    internal static List<string> RolloutSelfTest()
    {
        var failures = new List<string>();
        void Check(bool ok, string why) { if (!ok) failures.Add("concurrent rollout: " + why); }
        const string id = @"PCI\VEN_14C3&DEV_7961&SUBSYS_46801A3B&REV_00\TEST";
        Card.Info CardFor(string instance) => new(instance, CardCatalog.MatchActive(instance)!.HardwareId,
            "vendor", "vendor.inf", CardCatalog.MatchActive(instance)!, "MediaTek", Started: true);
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
                "fresh and legacy Concurrent settings stay on demand before an explicit selection");
            Check(cfg.KeepWindowsMac == keepMac && cfg.IdleSeconds == idle,
                "migration preserves unrelated preferences");
            Check(saved.Count == 1 && JsonSerializer.Deserialize<ServiceConfig>(saved[0])!.Mode == NetMode.OnDemand,
                "the on-demand migration is saved");
            // Run the actual mode command while paused to avoid hardware work.
            cfg.PausedAfterQuit = true;
            s.SetMode(NetMode.Concurrent);
            Check(cfg.ConcurrentOptInCards.Count == 1 && cfg.Mode == NetMode.Concurrent && s.EffectiveMode() == NetMode.Concurrent,
                "the normal mode selection explicitly enables this board");
            var enabled = JsonSerializer.Deserialize<ServiceConfig>(saved[^1])!;
            Check(enabled.ConcurrentAllowed(id.ToLowerInvariant()) && !enabled.ApplyCardModeDefault(id)
                && enabled.Mode == NetMode.Concurrent, "explicit opt-in survives persisted reload");
            s.SetMode(NetMode.OnDemand);
            Check(cfg.ConcurrentOptInCards.Count == 0 && cfg.Mode == NetMode.OnDemand && s.EffectiveMode() == NetMode.OnDemand,
                "explicit disable clears the opt-in");
            var disabled = JsonSerializer.Deserialize<ServiceConfig>(saved[^1])!;
            Check(!disabled.ConcurrentAllowed(id) && disabled.Mode == NetMode.OnDemand,
                "disabled mode and opt-in state survive reload");
            disabled.Mode = NetMode.Concurrent;
            Check(disabled.ApplyCardModeDefault(id), "a later inherited Concurrent default cannot re-enable the board");
            s.SetMode(NetMode.Concurrent);
            s.SetMode(NetMode.Off);
            Check(cfg.Mode == NetMode.Off && cfg.ConcurrentOptInCards.Count == 0,
                "Off is preserved and also revokes the opt-in");
        }
        foreach (var other in new[] { @"PCI\VEN_8086&DEV_2723", @"PCI\VEN_14C3&DEV_7922",
            @"PCI\VEN_14C3&DEV_7961&SUBSYS_46801A3B&REV_01", @"PCI\VEN_14C3&DEV_7961&SUBSYS_46821A3B&REV_00",
            @"PCI\VEN_14C3&DEV_0608" })
        {
            var cfg = new ServiceConfig();
            var s = new Supervisor(cfg, new KnownNetworks(), _ => { }, _ => { });
            var card = CardFor(other);
            s.SetCard(card);
            Check(cfg.Mode == NetMode.Concurrent && s.EffectiveMode() == CardCatalog.EffectiveMode(NetMode.Concurrent, card.Profile.Capabilities)
                && cfg.ConcurrentOptInCards.Count == 0, "other boards keep their original default and capability behavior");
        }
        foreach (var other in new[] { @"PCI\VEN_14C3&DEV_7961", id.Replace("REV_00", "REV_000"),
            id.Replace("46801A3B", "46821A3B"), id.Replace("REV_00", "REV_01") })
        {
            var cfg = new ServiceConfig();
            Check(!cfg.ApplyCardModeDefault(other) && !cfg.RecordModeChoice(other, NetMode.Concurrent)
                && cfg.ConcurrentOptInCards.Count == 0, "incomplete and near-miss IDs are unaffected");
        }
        var originalManual = Card.Manual;
        try
        {
            const string otherId = @"PCI\VEN_14C3&DEV_7922\OTHER";
            var cfg = new ServiceConfig { PausedAfterQuit = true };
            var saved = new List<string>();
            var s = new Supervisor(cfg, new KnownNetworks(), c => saved.Add(JsonSerializer.Serialize(c)), _ => { });
            s.SetCard(CardFor(otherId));
            Check(s.SetManualCard(id, "mt7922", () => CardFor(id)) == "", "manual card selection succeeds while paused");
            Check(s._activeInstanceId == id && cfg.Mode == NetMode.OnDemand && s.EffectiveMode() == NetMode.OnDemand,
                "manual selection updates the target identity and applies its default before launch");
            var migrated = JsonSerializer.Deserialize<ServiceConfig>(saved[^1])!;
            Check(migrated.ManualCard == id && migrated.Mode == NetMode.OnDemand && migrated.ConcurrentOptInCards.Count == 0,
                "manual selection persists the migrated mode with the chosen card");
            Check(saved.Count == 1, "manual selection and its mode migration are saved together");
            var legacyRestart = new Supervisor(migrated, new KnownNetworks(), _ => { }, _ => { });
            legacyRestart.SetCard(CardFor(id));
            Check(legacyRestart.EffectiveMode() == NetMode.OnDemand,
                "the unapproved manual selection remains on demand after restart");
            s.SetMode(NetMode.Concurrent);
            Check(cfg.ConcurrentAllowed(id) && cfg.ConcurrentOptInCards.SetEquals([CardCatalog.ConcurrentOptInKey(id)!]),
                "a mode selection after a paused card change records only the target board");
            var enabled = JsonSerializer.Deserialize<ServiceConfig>(saved[^1])!;
            var restarted = new Supervisor(enabled, new KnownNetworks(), _ => { }, _ => { });
            restarted.SetCard(CardFor(id));
            Check(enabled.ManualCard == id && restarted.EffectiveMode() == NetMode.Concurrent
                && ShouldResumeAfterQuit(restarted.EffectiveMode(), wake: false),
                "the persisted manual selection and opt-in allow Concurrent after restart and unpause");
            s.SetManualCard(otherId, "mt7922", () => CardFor(otherId));
            s.SetMode(NetMode.OnDemand);
            Check(s._activeInstanceId == otherId && cfg.ConcurrentAllowed(id),
                "a mode selection on another card preserves the previous board's opt-in");
            s.SetManualCard(id, "mt7922", () => CardFor(id));
            s.SetMode(NetMode.Concurrent);
            s.SetManualCard(id, "mt7922", () => null);
            s.SetMode(NetMode.Off);
            Check(s._activeInstanceId == "" && s._cardLabel == "" && cfg.ConcurrentAllowed(id),
                "a missing manual card clears stale identity and cannot revoke the previous board's opt-in");
            s.SetManualCard(id, "mt7922", () => CardFor(id));
            s.SetMode(NetMode.OnDemand);
            Check(!cfg.ConcurrentAllowed(id), "disabling the selected target still revokes its own opt-in");
        }
        finally { Card.Manual = originalManual; }
        return failures;
    }
}
