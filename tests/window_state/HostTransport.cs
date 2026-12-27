// Exercise HostClient with real redirected pipes and no WinUI dependencies.
// The same test executable plays the host in an isolated child process.
using System.Text.Json;
using ArchMap.Model;
using Microsoft.UI.Dispatching;

internal static class HostTransport
{
    internal const string Fixture = "COEVON_WINDOW_TEST_HOST";

    static bool Released(string file) =>
        SpinWait.SpinUntil(() => File.Exists(file), TimeSpan.FromSeconds(8));

    public static int Serve(string dir)
    {
        File.WriteAllText(Path.Combine(dir, $"{Environment.ProcessId}.pid"), "");
        if (!Released(Path.Combine(dir, "start"))) return 1;
        Console.WriteLine("""{"event":"ready","protocol":1}""");
        // A synchronous writer will block until the watchdog releases this
        // read. The window must get control back before the first read.
        if (!Released(Path.Combine(dir, "read"))) File.WriteAllText(Path.Combine(dir, "blocked"), "");
        var ordinal = 0;
        while (Console.ReadLine() is { } line)
        {
            using var call = JsonDocument.Parse(line);
            var id = call.RootElement.GetProperty("id").GetInt64();
            var method = call.RootElement.GetProperty("method").GetString();
            if (method == "quit") return 0;
            if (method == "chatDraft" && call.RootElement.GetProperty("params").GetProperty("text").GetString()?.Length != 524288)
                return 1;
            Console.WriteLine(JsonSerializer.Serialize(new { id, result = ++ordinal }));
        }
        return 0;
    }

    public static async Task CheckAsync(string dir)
    {
        var program = Path.ChangeExtension(typeof(HostTransport).Assembly.Location, OperatingSystem.IsWindows() ? ".exe" : null);
        if (!File.Exists(program)) throw new InvalidOperationException("Run the test with its apphost enabled");
        var before = Environment.GetEnvironmentVariable("ARCHMAP_HOST");
        Environment.SetEnvironmentVariable(Fixture, dir);
        Environment.SetEnvironmentVariable("ARCHMAP_HOST", program);
        try
        {
            using var client = new HostClient(new DispatcherQueue());
            var ready = Task.WhenAll(client.StartAsync(), client.StartAsync());
            File.WriteAllText(Path.Combine(dir, "start"), "");
            await ready.WaitAsync(TimeSpan.FromSeconds(15));
            if (Directory.GetFiles(dir, "*.pid").Length != 1) throw new InvalidOperationException("Duplicate host");
            var large = client.CallAsync("chatDraft", new { text = new string('x', 524288) });
            File.WriteAllText(Path.Combine(dir, "read"), "");
            var calls = Enumerable.Range(0, 120).Select(i => client.CallAsync("echo", new { item = i }));
            var replies = await Task.WhenAll(calls.Prepend(large)).WaitAsync(TimeSpan.FromSeconds(12));
            if (File.Exists(Path.Combine(dir, "blocked")) || replies.Where((v, i) => v.GetInt32() != i + 1).Any())
                throw new InvalidOperationException("Pipe blocked the caller or reordered requests");
            var lost = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
            client.Lost += _ => lost.TrySetResult();
            var pending = Enumerable.Range(0, 7).Select(i => client.CallAsync(i == 0 ? "quit" : "echo")).ToList();
            try { await Task.WhenAll(pending).WaitAsync(TimeSpan.FromSeconds(10)); }
            catch (HostClient.HostError) { }
            await lost.Task.WaitAsync(TimeSpan.FromSeconds(10));
            if (client.Connected || pending.Any(t => !t.IsFaulted))
                throw new InvalidOperationException("A request outlived its host");
        }
        finally
        {
            Environment.SetEnvironmentVariable("ARCHMAP_HOST", before);
            Environment.SetEnvironmentVariable(Fixture, null);
        }
    }
}

// The dispatch adapter runs callbacks inline. HostClient itself owns all
// synchronization around the pending calls and process lifecycle.
namespace Microsoft.UI.Dispatching
{
    public sealed class DispatcherQueue { public bool TryEnqueue(Action callback) { callback(); return true; } }
}
namespace ArchMap
{
    public static class App { public static void Guard(Action f) => f(); }
}
namespace ArchMap.Ui
{
    public static class Tr { public static string T(string key, params (string, object)[] args) => key; }
}
namespace ArchMap.Model
{
    public static class TeamWords { public static string Error(string raw) => raw; }
}
