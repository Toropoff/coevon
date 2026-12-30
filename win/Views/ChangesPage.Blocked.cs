using ArchMap.Model;
using ArchMap.Ui;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using System.Text.Json;

namespace ArchMap.Views;

/// <summary>
/// The edits the guard refused the connected coding tools: what they reached for, whether the map or the code joins it to
/// what they may change, and letting such a file in.
/// </summary>
public sealed partial class ChangesPage
{
    sealed record BlockedFile(string File, int Count, string[] Ops, string? Via, bool CanAllow, string? Expected, string Rule, string? DraftKey);
    sealed record BlockedEdits(int Count, List<BlockedFile> Connected, List<BlockedFile> Other, int? ConnectedCount, string Expected);
    sealed record Approval(string File, string Detail);
    sealed record GuardReview(BlockedEdits? Blocked, List<Approval>? Widened, int WidenedCount, string? AuditWarning);

    // What the guard refused, on the map it was asked for, and what it was last asked about.
    GuardReview? blocked;
    string? blockedMap, blockedAsked;
    int blockedRequest;
    // Memory only, and only while the corresponding file offer still exists.
    Dictionary<string, string> reasons = new();

    /// <summary>The page is turned to: the guard may have refused something since.</summary>
    public void Opened()
    {
        blockedAsked = null;
        Refresh();
    }

    static async Task<GuardReview?> ReadBlocked(MapData map, string[] more, string? reason = null)
    {
        var args = new List<string> { "--repo", map.Repo, "blocked" };
        args.AddRange(more);
        if (reason != null) args.Add("--reason-stdin");
        var raw = await Engine.RunAsync(map.MapPath, args, CancellationToken.None, reason);
        var review = JsonSerializer.Deserialize<GuardReview>(raw, HostClient.Json);
        return review?.Blocked != null || review?.Widened?.Count > 0 || review?.AuditWarning != null ? review : null;
    }

    /// <summary>Asks once for each state of the map and the code. A limit that can't be read says so where it is set.</summary>
    async Task LookForBlocked(MapData map, string about)
    {
        if (blockedAsked == about) return;
        blockedAsked = about;
        var request = ++blockedRequest;
        GuardReview? found = null;
        try { found = await ReadBlocked(map, []); }
        catch (Exception e) when (IsEngineProblem(e)) { found = new(null, null, 0, Tr.T("blocked-read-failed")); }
        if (request == blockedRequest) SetBlocked(map, found);
    }

    static bool IsEngineProblem(Exception e) =>
        e is Engine.LoadError or JsonException or IOException or System.ComponentModel.Win32Exception;

    static string ReviewKey(MapData map) => KeyedStack.Version(map.MapPath, map.Repo, map.Doc.Revision, Tr.Current);

    bool Current(MapData map) => shell.Data is { } current && ReviewKey(current) == ReviewKey(map);

    void SetBlocked(MapData map, GuardReview? found)
    {
        if (!Current(map)) return;
        var key = ReviewKey(map);
        var same = found == null ? blocked == null : blockedMap == key && KeyedStack.Version(blocked) == KeyedStack.Version(found);
        if (same) return;
        var next = new Dictionary<string, string>();
        if (found?.Blocked is { } pending)
            foreach (var file in pending.Connected)
                if (file.CanAllow && file.DraftKey is { } draft)
                    next[draft] = blockedMap == key ? reasons.GetValueOrDefault(draft, "") : "";
        reasons = next;
        (blocked, blockedMap) = (found, key);
        Refresh();
    }

    static UIElement WidenedCard(List<Approval> files, int total)
    {
        var all = Kit.Column(10, Kit.Strong(Tr.T("viewer-widened-title")));
        foreach (var file in files)
            all.Children.Add(Kit.Column(2, Kit.Selectable(Kit.Mono(file.File)), Kit.Selectable(Kit.Hint(file.Detail))));
        if (total > files.Count) all.Children.Add(Kit.Hint(Tr.T("oneshot-problems-more", ("count", total - files.Count))));
        return Kit.Card(all);
    }

    /// <summary>All of them, with a button on each file that can be let in.</summary>
    UIElement BlockedCard(MapData map, BlockedEdits found)
    {
        var clear = Kit.Ghost("\uE75C", Tr.T("blocked-clear"), () => ChangeBlocked(map, null, found.Expected), Tr.T("blocked-clear-tip"));
        var all = Kit.Column(10, Kit.Split(Kit.Column(2, Kit.Strong(Tr.T("blocked-title")),
            Kit.Hint(Tr.T("blocked-files", ("count", found.Count), ("connected", found.ConnectedCount ?? found.Connected.Count)))), clear));
        foreach (var (tone, title, files) in new[] {
            ("warn", "viewer-blocked-connected", found.Connected), ((string?)null, "viewer-blocked-other", found.Other) })
        {
            if (files.Count == 0) continue;
            all.Children.Add(Kit.Tone(tone, Tr.T(title)));
            foreach (var f in files) all.Children.Add(BlockedRow(map, f));
        }
        all.Children.Add(Kit.Hint(Tr.T("viewer-blocked-note")));
        return Kit.Card(all);
    }

    UIElement BlockedRow(MapData map, BlockedFile f)
    {
        var said = string.Join(Tr.T("list-sep"), f.Ops.Select(op => OpName(op, f.Rule))) + " · " + Tr.T("viewer-blocked-times", ("count", f.Count));
        if (f.Via != null) said += " · " + Tr.T("viewer-blocked-via", ("name", f.Via));
        var words = Kit.Column(2, Kit.Selectable(Kit.Mono(f.File)), Kit.Hint(said));
        if (!f.CanAllow || f.Expected == null) return words;
        var reason = new TextBox { PlaceholderText = Tr.T("blocked-reason-placeholder") };
        if (f.DraftKey is { } draft)
        {
            reason.Text = reasons.GetValueOrDefault(draft, "");
            reason.TextChanged += (_, _) =>
            {
                if (reasons.ContainsKey(draft)) reasons[draft] = reason.Text;
            };
        }
        AutomationProperties.SetName(reason, reason.PlaceholderText);
        AutomationProperties.SetAutomationId(reason, "BlockedReason");
        words.Children.Add(reason);
        var allow = Kit.Secondary("\uE710", Tr.T("blocked-allow"), () =>
            ChangeBlocked(map, f.File, f.Expected, string.IsNullOrWhiteSpace(reason.Text) ? null : reason.Text.Trim()), Tr.T("blocked-allow-tip"));
        AutomationProperties.SetAutomationId(allow, "BlockedAllow");
        return Kit.Split(words, Kit.Row(4, Kit.Ghost("\uE8A7", Tr.T("changes-open-file"), () => shell.OpenCodeAt(f.File, 1)), allow));
    }

    /// <summary>Changes the limit or the records, and shows what is left.</summary>
    async Task<bool> ChangeBlocked(MapData map, string? allowed, string expected, string? reason = null)
    {
        if (!Current(map)) return false;
        try
        {
            var check = "--expected=" + expected;
            var left = await ReadBlocked(map, allowed == null ? ["--clear", check] : ["--allow=" + allowed, "--source=desktop", check], reason);
            // A read started before this action must not put the pending button back.
            if (!Current(map)) return true;
            ++blockedRequest;
            if (allowed != null) shell.ShowMessage(Tr.T("blocked-allowed", ("file", allowed)));
            SetBlocked(map, left);
            return true;
        }
        catch (Exception e) when (IsEngineProblem(e))
        {
            if (!Current(map)) return false;
            Opened();
            shell.ShowMessage(e.Message, error: true);
            return false;
        }
    }

    static string OpName(string op, string rule) => op switch
    {
        "create" => Tr.T("viewer-blocked-create"),
        "delete" => Tr.T("viewer-blocked-delete"),
        "move" => Tr.T("viewer-blocked-move"),
        "edit" when rule == "unavailable" => Tr.T("viewer-blocked-unavailable"),
        _ => Tr.T("viewer-blocked-edit"),
    };
}
