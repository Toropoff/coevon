// Run the desktop's actual state code without WinUI or any user profile.
using System.Text.Json.Nodes;
using ArchMap.Model;

if (Environment.GetEnvironmentVariable(HostTransport.Fixture) is { Length: > 0 } host)
    return HostTransport.Serve(host);

var root = Directory.CreateTempSubdirectory("coevon-window-state-");
var failed = 0;
void Check(string name, Action<string> scenario)
{
    var dir = Path.Combine(root.FullName, name);
    Directory.CreateDirectory(dir);
    Engine.LocalBase = Path.Combine(dir, "native");
    Engine.LegacyBase = Path.Combine(dir, "legacy");
    try
    {
        scenario(Path.Combine(dir, "map.json"));
        Console.WriteLine($"PASS {name}");
    }
    catch (Exception e)
    {
        failed++;
        Console.Error.WriteLine($"FAIL {name} {e.Message}");
    }
}
static void Expect(bool ok, string what)
{
    if (!ok) throw new InvalidOperationException(what);
}
static string SavedFile() => Directory.GetFiles(Path.Combine(Engine.LocalBase, "maps"), "*.json").Single();

try
{
    Check("ordered-host-transport", map =>
        HostTransport.CheckAsync(Path.GetDirectoryName(map)!).GetAwaiter().GetResult());
    Check("independent-edits", map =>
    {
        var first = AppState.Load(map);
        var other = AppState.Load(map);
        first.Sel = ["A2"];
        first.Note = "请保留此备注";
        first.Save(map);
        other.Details = false;
        other.Tests["checkout"] = new("check", ["--all"], 120);
        other.Save(map);
        first.PaneWidth = 510;
        first.Save(map);
        var disk = AppState.Load(map);
        Expect(!disk.Details && disk.Tests.ContainsKey("checkout") && disk.PaneWidth == 510,
            "an unrelated window overwrote settings");
        Expect(disk.Note == first.Note && disk.Sel.SequenceEqual(["A2"]), "draft lost or retargeted");
    });
    Check("note-conflict", map =>
    {
        var first = AppState.Load(map);
        var other = AppState.Load(map);
        first.Note = "confirmed";
        first.Save(map);
        var before = File.ReadAllBytes(SavedFile());
        other.Note = "unsaved";
        Expect(other.Save(map) == StateSave.Conflict, "a competing edit must be reported");
        Expect(File.ReadAllBytes(SavedFile()).SequenceEqual(before), "a conflicting draft replaced the first note");
        Expect(other.Note == "unsaved", "local draft lost");
    });
    Check("test-commands", map =>
    {
        var first = AppState.Load(map);
        first.Tests["old"] = new("old", [], 10);
        first.Save(map);
        var other = AppState.Load(map);
        first.Tests.Remove("old");
        first.Tests["lint"] = new("lint", [], 20);
        first.Save(map);
        other.Tests["build"] = new("build", ["a b"], 30);
        other.Save(map);
        var saved = AppState.Load(map);
        Expect(saved.Tests.Keys.Order().SequenceEqual(["build", "lint"]), "removed command restored or new one lost");
    });
    Check("corrupt-json", map =>
    {
        var state = AppState.Load(map);
        state.Note = "saved";
        state.Save(map);
        var file = SavedFile();
        File.WriteAllText(file, "{");
        var stale = AppState.Load(map);
        stale.Note = "temporary";
        Expect(stale.Save(map) == StateSave.Unavailable, "missing save error");
        Expect(File.ReadAllText(file) == "{", "unreadable preferences were silently overwritten");
    });
    Check("stale-selection", map =>
    {
        var first = AppState.Load(map);
        var other = AppState.Load(map);
        first.Sel = ["A2"];
        first.Note = "for A2";
        first.Goals.Add("speed");
        first.Save(map);
        other.Sel = ["A3"];
        other.View = "flow";
        Expect(other.Save(map) == StateSave.Saved, "independent navigation refused");
        var disk = AppState.Load(map);
        Expect(disk.View == "flow" && disk.Note == first.Note && disk.Sel.SequenceEqual(first.Sel)
            && disk.Goals.SequenceEqual(first.Goals), "navigation retargeted a draft");
        other.Note = "for A3";
        Expect(other.Save(map) == StateSave.Conflict, "the stale window lost its baseline");
    });
    Check("same-command-conflict", map =>
    {
        var first = AppState.Load(map);
        var other = AppState.Load(map);
        first.Tests["test"] = new("first", [], 15);
        first.Save(map);
        var before = File.ReadAllBytes(SavedFile());
        other.Note = "also changed locally";
        other.Tests["test"] = new("second", [], 15);
        Expect(other.Save(map) == StateSave.Conflict, "both versions of one command were accepted");
        Expect(before.SequenceEqual(File.ReadAllBytes(SavedFile())), "partial write before conflict");
    });
    Check("failed-replace-retry", map =>
    {
        var state = AppState.Load(map);
        state.Note = "before";
        state.Save(map);
        var file = SavedFile();
        var data = JsonNode.Parse(File.ReadAllText(file))!.AsObject();
        data["future"] = "unchanged";
        File.WriteAllText(file, data.ToJsonString());
        state.Note = "after";
        if (OperatingSystem.IsWindows())
        {
            using var held = File.Open(file, FileMode.Open, FileAccess.Read, FileShare.Read);
            Expect(state.Save(map) == StateSave.Unavailable, "locked file was not preserved");
            Expect(AppState.Load(map).Note == "before", "failed write lost the previous note");
            Expect(Directory.GetFiles(Path.GetDirectoryName(file)!).Length == 1, "temporary file leaked");
        }
        Expect(state.Save(map) == StateSave.Saved, "later retry failed");
        Expect(AppState.Load(map).Note == "after", "lost the pending edit");
        Expect(JsonNode.Parse(File.ReadAllText(file))!["future"]?.ToString() == "unchanged", "unknown field removed");
    });
    Check("concurrent-writers", map =>
    {
        for (var round = 0; round < 12; round++)
        {
            var a = AppState.Load(map);
            var b = AppState.Load(map);
            a.Note = "version " + round;
            b.Tests["run"] = new("check", ["--round", round.ToString()], 30);
            using var ready = new Barrier(2);
            StateSave Write(AppState s)
            {
                Expect(ready.SignalAndWait(TimeSpan.FromSeconds(10)), "timeout");
                return s.Save(map);
            }
            var states = new[] { a, b };
            var results = Task.WhenAll(states.Select(s => Task.Run(() => Write(s)))).GetAwaiter().GetResult();
            // A slow flush may exceed the other window's bounded mutex wait.
            // Require progress, then retry only an unavailable writer with its original baseline.
            Expect(results.Contains(StateSave.Saved), $"neither writer saved: {string.Join(", ", results)}");
            for (var i = 0; i < results.Length; i++)
            {
                if (results[i] == StateSave.Unavailable) results[i] = states[i].Save(map);
                Expect(results[i] == StateSave.Saved, $"writer {i} returned {results[i]}");
            }
            var disk = AppState.Load(map);
            Expect(disk.Note == a.Note && disk.Tests["run"].Args.SequenceEqual(b.Tests["run"].Args),
                "parallel edits overwritten");
        }
    });
    Check("current-and-legacy-views", map =>
    {
        var state = AppState.Load(map);
        state.View = "changes";
        state.Save(map);
        Expect(AppState.Load(map).View == "changes", "today’s Changes page was reopened as To-do");
        var file = SavedFile();
        var legacy = Directory.CreateDirectory(Path.Combine(Engine.LegacyBase, "state"));
        File.Move(file, Path.Combine(legacy.FullName, Path.GetFileName(file)));
        Expect(AppState.Load(map).View == "todo", "old changes basket no longer migrates");
    });
}
finally { root.Delete(recursive: true); }
return failed == 0 ? 0 : 1;

namespace ArchMap.Model
{
    internal static class Engine
    {
        public static string LocalBase { get; set; } = "";
        public static string LegacyBase { get; set; } = "";
    }
}
