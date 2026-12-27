using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace ArchMap.Model;

/// <summary>
/// What this window remembers per map: selection, page, panes and the note being written. The to-do list, dispatch choices,
/// conversations and recent projects belong to archmap-host. A map opened for the first time starts from what an earlier
/// version had saved for it.
/// </summary>
public sealed class AppState
{
    public List<string> Sel { get; set; } = new();
    public string View { get; set; } = "guide";
    public string Action { get; set; } = "optimize";
    public List<string> Goals { get; set; } = new();
    public string Note { get; set; } = "";
    public bool Details { get; set; } = true;
    public double PaneWidth { get; set; } = 400;
    public bool AllEdges { get; set; }
    public bool Overview { get; set; }
    /// <summary>The last command each required test ran with in this project, by test name, so the next task starts from it.</summary>
    public Dictionary<string, SavedTest> Tests { get; set; } = new();

    static readonly JsonSerializerOptions Options = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        PropertyNameCaseInsensitive = true,
        WriteIndented = false,
        Encoder = System.Text.Encodings.Web.JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
    };

    /// <summary>The same key every version uses: sha1(resolved path, lower case)[:16].</summary>
    static string Name(string mapPath)
    {
        var full = Path.GetFullPath(mapPath).ToLowerInvariant();
        return Convert.ToHexString(SHA1.HashData(Encoding.UTF8.GetBytes(full))).ToLowerInvariant()[..16] + ".json";
    }

    static string FileFor(string mapPath) => Path.Combine(Engine.LocalBase, "maps", Name(mapPath));

    JsonObject? saved;
    JsonObject Snapshot() => JsonSerializer.SerializeToNode(this, Options)!.AsObject();

    static JsonObject? Read(string file)
    {
        try
        {
            using var input = new FileStream(file, FileMode.Open, FileAccess.Read, FileShare.Read | FileShare.Delete);
            using var text = new StreamReader(input, new UTF8Encoding(false, true));
            return JsonNode.Parse(text.ReadToEnd()) as JsonObject ?? throw new JsonException();
        }
        catch (Exception e) when (e is FileNotFoundException or DirectoryNotFoundException) { return null; }
    }

    static bool StateError(Exception e) =>
        e is IOException or UnauthorizedAccessException or JsonException or ArgumentException;

    public static AppState Load(string mapPath)
    {
        var state = new AppState();
        try
        {
            var data = Read(FileFor(mapPath));
            var legacy = data == null;
            data ??= Read(Path.Combine(Engine.LegacyBase, "state", Name(mapPath)));
            if (data != null) state = Parse(data, legacy);
        }
        catch (Exception e) when (StateError(e)) { /* Save rechecks before replacing a damaged file. */ }
        state.saved = state.Snapshot();
        return state;
    }

    static AppState Parse(JsonObject node, bool legacy)
    {
        var state = new AppState();
        if (node["sel"] is JsonArray sel) state.Sel = sel.Select(x => x?.ToString() ?? "").Where(x => x.Length > 0).ToList();
        if (node["view"]?.ToString() is { Length: > 0 } v)
            state.View = v switch
            {
                // The page was renamed when it became the shared to-do list.
                "changes" when legacy => "todo",
                "guide" or "flow" or "graph" or "modules" or "todo" or "tasks" or "team" or "changes" => v,
                _ => "graph",
            };
        if (node["action"]?.ToString() is { Length: > 0 } a) state.Action = a;
        if (node["goals"] is JsonArray g) state.Goals = g.Select(x => x?.ToString() ?? "").ToList();
        state.Note = node["note"]?.ToString() ?? "";
        if (node["details"] is JsonValue d && d.TryGetValue<bool>(out var dv)) state.Details = dv;
        if (node["pane_width"] is JsonValue pw && pw.TryGetValue<double>(out var width) && width is >= 340 and <= 640) state.PaneWidth = width;
        if (node["all_edges"] is JsonValue e && e.TryGetValue<bool>(out var ev)) state.AllEdges = ev;
        if (node["overview"] is JsonValue o && o.TryGetValue<bool>(out var ov)) state.Overview = ov;
        if (node["tests"] is JsonObject tests)
            foreach (var (name, value) in tests)
                if (value is JsonObject c && c["program"]?.ToString() is { Length: > 0 } program)
                    state.Tests[name] = new SavedTest(program,
                        c["args"] is JsonArray args ? args.Select(x => x?.ToString() ?? "").ToList() : [],
                        c["timeout"] is JsonValue tv && tv.TryGetValue<int>(out var seconds) ? seconds : 120);
        return state;
    }

    // The command, purpose, target and note describe one order. A window
    // that only navigated must not move another window's draft to its selection.
    static readonly string[] Draft = ["action", "goals", "note"];
    static bool Merge(JsonObject before, JsonObject local, JsonObject file)
    {
        var disk = Parse(file, false).Snapshot();
        static bool Changed(JsonObject a, JsonObject b, string key) => !JsonNode.DeepEquals(a[key], b[key]);
        static bool Edited(JsonObject a, JsonObject b) => Draft.Any(k => Changed(a, b, k));
        bool mine = Edited(before, local), theirs = Edited(before, disk);
        if (mine && theirs && (Edited(local, disk) || Changed(local, disk, "sel"))) return false;
        if (mine)
        {
            foreach (var field in Draft) file[field] = local[field]?.DeepClone();
            file["sel"] = local["sel"]?.DeepClone();
        }
        else if (!theirs && Changed(before, local, "sel")) file["sel"] = local["sel"]?.DeepClone();
        foreach (var field in new[] { "view", "details", "pane_width", "all_edges", "overview" })
            if (Changed(before, local, field)) file[field] = local[field]?.DeepClone();

        // Save each command independently. A stale window cannot bring
        // back a removed command just because a different test was edited.
        var was = before["tests"]!.AsObject();
        var now = local["tests"]!.AsObject();
        var other = disk["tests"]!.AsObject();
        foreach (var key in was.Select(p => p.Key).Union(now.Select(p => p.Key)))
        {
            if (!Changed(was, now, key)) continue;
            if (Changed(was, other, key) && Changed(now, other, key)) return false;
            if (file["tests"] is not JsonObject) file["tests"] = new JsonObject();
            if (now[key] is { } command) file["tests"]![key] = command.DeepClone();
            else file["tests"]!.AsObject().Remove(key);
        }
        return true;
    }

    internal static void WriteFile<T>(string file, T value)
    {
        var parent = Path.GetDirectoryName(file)!;
        Directory.CreateDirectory(parent);
        var temp = Path.Combine(parent, Path.GetRandomFileName());
        var output = new FileStream(temp, FileMode.CreateNew, FileAccess.Write, FileShare.None);
        try
        {
            using (output)
            {
                JsonSerializer.Serialize(output, value, Options);
                output.Flush(flushToDisk: true);
            }
            File.Move(temp, file, overwrite: true);
        }
        catch
        {
            File.Delete(temp);
            throw;
        }
    }

    public StateSave Save(string mapPath)
    {
        try
        {
            var file = FileFor(mapPath);
            var local = Snapshot();
            var before = saved ?? new AppState().Snapshot();
            if (JsonNode.DeepEquals(local, before) && File.Exists(file)) return StateSave.Saved;
            // The lock outlives replacement of the JSON file. Never wait
            // indefinitely for a different window on the UI thread.
            using var gate = new Mutex(false, "Coevon.WindowState." + Name(file));
            try { if (!gate.WaitOne(100)) return StateSave.Unavailable; }
            catch (AbandonedMutexException) { /* Acquired after another window exited. */ }
            try
            {
                var disk = Read(file);
                if (disk != null && !Merge(before, local, disk)) return StateSave.Conflict;
                WriteFile(file, disk ?? local);
                // Only advance the baseline of the controls this window saw.
                saved = local;
                return StateSave.Saved;
            }
            finally { gate.ReleaseMutex(); }
        }
        catch (Exception e) when (StateError(e)) { return StateSave.Unavailable; }
    }
}

public enum StateSave { Saved, Conflict, Unavailable }

/// <summary>A required test's command as the person last saved it.</summary>
public sealed record SavedTest(string Program, List<string> Args, int Timeout);
