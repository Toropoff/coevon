using ArchMap.Ui;
using System.Diagnostics;
using System.Text;
using System.Text.Encodings.Web;
using System.Text.Json;
using System.Threading.Channels;
using Microsoft.UI.Dispatching;

namespace ArchMap.Model;

/// <summary>
/// Talks to archmap-host, which owns projects, the to-do list, dispatch, tasks and conversations. Every rule lives there;
/// the window only shows what it sends and passes on what the user decides. Closing its input ends the process, and it
/// stops running agents first. All events are raised on the UI thread.
/// </summary>
public sealed class HostClient : IDisposable
{
    const int Protocol = 1;

    public static readonly JsonSerializerOptions Json = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
        Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
    };

    public sealed class HostError(string message) : Exception(message);

    readonly DispatcherQueue queue;
    readonly Dictionary<string, JsonElement> state = [];
    readonly Dictionary<long, TaskCompletionSource<JsonElement>> waiting = [];
    readonly object gate = new();
    Process? process;
    ChannelWriter<string>? outgoing;
    Task? starting;
    long nextId;
    bool closing;

    /// <summary>One scope changed. Read it with <see cref="Get{T}"/>.</summary>
    public event Action<string>? Changed;
    public event Action<string, string>? Message;
    public event Action<string>? Copy;
    public event Action<string, bool>? Navigate;
    /// <summary>The process ended on its own. Running work has been stopped and recorded by then.</summary>
    public event Action<string>? Lost;

    public bool Connected { get; private set; }

    public HostClient(DispatcherQueue queue) => this.queue = queue;

    static string FindExecutable()
    {
        var chosen = Environment.GetEnvironmentVariable("ARCHMAP_HOST");
        if (!string.IsNullOrWhiteSpace(chosen) && Path.IsPathFullyQualified(chosen) && File.Exists(chosen)) return chosen;
        var bundled = Path.Combine(AppContext.BaseDirectory, "coevon-host.exe");
        return File.Exists(bundled) ? bundled : throw new HostError(Tr.T("host-installation-incomplete-archmap-host"));
    }

    /// <summary>Starts the process and waits until it speaks the expected protocol.</summary>
    public Task StartAsync()
    {
        lock (gate)
        {
            if (closing) return Task.FromException(new HostError(Tr.T("host-background-service-isn-t-2")));
            if (Connected) return Task.CompletedTask;
            if (starting is { IsCompleted: false }) return starting;
            return starting = StartCoreAsync();
        }
    }

    async Task StartCoreAsync()
    {
        var info = new ProcessStartInfo(FindExecutable())
        {
            UseShellExecute = false, CreateNoWindow = true, WorkingDirectory = AppContext.BaseDirectory,
            RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true,
            StandardInputEncoding = new UTF8Encoding(false), StandardOutputEncoding = Encoding.UTF8,
            StandardErrorEncoding = Encoding.UTF8,
        };
        Process started;
        try { started = Process.Start(info) ?? throw new HostError(Tr.T("host-background-service-can-t")); }
        catch (System.ComponentModel.Win32Exception e) { throw new HostError(e.Message); }
        process = started;
        state.Clear();
        var lines = Channel.CreateUnbounded<string>(new() { SingleReader = true });
        outgoing = lines.Writer;
        var ready = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        _ = Task.Run(() => WriteAsync(started, lines.Reader));
        _ = Task.Run(() => ReadAsync(started, ready));
        try { await ready.Task.WaitAsync(TimeSpan.FromSeconds(15)); }
        catch (Exception e) when (e is TimeoutException or HostError)
        {
            lines.Writer.TryComplete();
            Kill(started);
            throw e is HostError ? e : new HostError(Tr.T("host-background-service-isn-t"));
        }
        lock (gate)
        {
            if (closing || !ReferenceEquals(process, started) || started.HasExited)
                throw new HostError(Tr.T("host-background-service-quit-as"));
            Connected = true;
        }
    }

    // One writer keeps requests in order. A full pipe must never stall the
    // window or prevent its close timeout from running.
    async Task WriteAsync(Process source, ChannelReader<string> lines)
    {
        try
        {
            using var input = source.StandardInput;
            await foreach (var line in lines.ReadAllAsync())
            {
                await input.WriteLineAsync(line);
                await input.FlushAsync();
            }
        }
        catch (Exception e) when (e is IOException or ObjectDisposedException or InvalidOperationException)
        {
            queue.TryEnqueue(() => App.Guard(() => Ended(source, e.Message)));
        }
    }

    static async Task<string> Diagnostics(StreamReader input)
    {
        var tail = new StringBuilder();
        var buffer = new char[8192];
        int read;
        while ((read = await input.ReadAsync(buffer)) > 0)
        {
            tail.Append(buffer, 0, read);
            if (tail.Length > 64 * 1024) tail.Remove(0, tail.Length - 32 * 1024);
        }
        return tail.ToString().Trim();
    }

    async Task ReadAsync(Process source, TaskCompletionSource ready)
    {
        // Diagnostics go to stderr. Reading them keeps the pipe from filling up and blocking the host.
        var errors = Diagnostics(source.StandardError);
        try
        {
            while (await source.StandardOutput.ReadLineAsync() is { } line)
            {
                JsonElement message;
                try { message = JsonSerializer.Deserialize<JsonElement>(line); }
                catch (JsonException) { continue; }
                if (message.ValueKind != JsonValueKind.Object) continue;
                if (message.TryGetProperty("event", out var kind) && kind.ValueKind == JsonValueKind.String && kind.GetString() == "ready")
                {
                    if (message.TryGetProperty("protocol", out var protocol) && protocol.ValueKind == JsonValueKind.Number
                        && protocol.TryGetInt32(out var version) && version == Protocol) ready.TrySetResult();
                    else ready.TrySetException(new HostError(Tr.T("host-window-background-service-are")));
                }
                else queue.TryEnqueue(() => App.Guard(() => { if (ReferenceEquals(process, source)) Receive(message); }));
            }
        }
        catch (Exception e) when (e is IOException or ObjectDisposedException or InvalidOperationException) { }
        var detail = "";
        // A child may have inherited stderr. A closed reply pipe is final.
        try { detail = await errors.WaitAsync(TimeSpan.FromSeconds(1)); }
        catch (Exception e) when (e is IOException or ObjectDisposedException or TimeoutException) { }
        ready.TrySetException(new HostError(detail.Length > 0 ? detail : Tr.T("host-background-service-quit-as")));
        queue.TryEnqueue(() => App.Guard(() => Ended(source, detail)));
    }

    void Ended(Process source, string detail)
    {
        bool wasConnected;
        List<TaskCompletionSource<JsonElement>> pending;
        lock (gate)
        {
            if (!ReferenceEquals(process, source)) return;
            process = null;
            outgoing?.TryComplete();
            outgoing = null;
            wasConnected = Connected;
            Connected = false;
            pending = [.. waiting.Values];
            waiting.Clear();
        }
        // Nobody should wait for an answer that can no longer come.
        foreach (var call in pending) call.TrySetException(new HostError(Tr.T("host-background-service-disconnected-s")));
        if (wasConnected && !closing)
            Lost?.Invoke(detail.Length > 0 ? Tr.T("host-background-service-quit", ("detail", detail)) : Tr.T("host-background-service-quit-2"));
    }

    void Receive(JsonElement message)
    {
        if (message.TryGetProperty("event", out var kind))
        {
            switch (kind.GetString())
            {
                case "state":
                    var scope = message.GetProperty("scope").GetString()!;
                    state[scope] = message.GetProperty("data");
                    Changed?.Invoke(scope);
                    break;
                case "message":
                    Message?.Invoke(message.GetProperty("tone").GetString()!, message.GetProperty("text").GetString()!);
                    break;
                case "copy":
                    Copy?.Invoke(message.GetProperty("text").GetString()!);
                    break;
                case "navigate":
                    Navigate?.Invoke(message.GetProperty("page").GetString()!,
                        message.TryGetProperty("trial", out var trial) && trial.ValueKind == JsonValueKind.True);
                    break;
            }
            return;
        }
        TaskCompletionSource<JsonElement>? call;
        lock (gate)
        {
            if (!message.TryGetProperty("id", out var id) || id.ValueKind != JsonValueKind.Number ||
                !waiting.Remove(id.GetInt64(), out call)) return;
        }
        if (message.TryGetProperty("error", out var error)) call.TrySetException(new HostError(TeamWords.Error(error.GetString()!)));
        else call.TrySetResult(message.TryGetProperty("result", out var result) ? result : default);
    }

    public JsonElement Raw(string scope) => state.GetValueOrDefault(scope);

    public T? Get<T>(string scope) where T : class =>
        state.TryGetValue(scope, out var data) && data.ValueKind == JsonValueKind.Object ? data.Deserialize<T>(Json) : null;

    /// <summary>Sends one request. The state it changes arrives before this completes.</summary>
    public async Task<JsonElement> CallAsync(string method, object? parameters = null)
    {
        var answer = new TaskCompletionSource<JsonElement>(TaskCreationOptions.RunContinuationsAsynchronously);
        lock (gate)
        {
            if (!Connected || outgoing == null) throw new HostError(Tr.T("host-background-service-isn-t-2"));
            var id = ++nextId;
            var line = JsonSerializer.Serialize(new { id, method, @params = parameters ?? new { } }, Json);
            if (!outgoing.TryWrite(line)) throw new HostError(Tr.T("host-background-service-disconnected-so"));
            waiting[id] = answer;
        }
        return await answer.Task;
    }

    static void Kill(Process target)
    {
        try { target.Kill(entireProcessTree: true); }
        catch (Exception e) when (e is InvalidOperationException or System.ComponentModel.Win32Exception) { }
    }

    /// <summary>Lets the host stop its agents and record it. It keeps running just long enough to do so.</summary>
    public void Dispose()
    {
        lock (gate)
        {
            closing = true;
            Connected = false;
            outgoing?.TryComplete();
        }
    }
}
