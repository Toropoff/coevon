using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;
using Windows.Graphics.Imaging;
using Windows.Storage.Streams;

namespace ArchMap.Ui;

/// <summary>Render only this window's XAML, even if another app covers it.</summary>
public static class Shot
{
    // Keep the largest raw BGRA buffer within 256 MiB. Validate the logical
    // size before creating the window and the scaled size before rendering.
    public static bool ValidSize(double width, double height) =>
        width is > 0 and <= 16384 && height is > 0 and <= 16384 && width * height <= 64 * 1024 * 1024;

    public static void Fail(string path, Exception error)
    {
        Environment.ExitCode = 1;
        if (string.IsNullOrWhiteSpace(path)) return;
        try
        {
            // A diagnostic side file is ours to create, never to truncate.
            using var output = new StreamWriter(new FileStream(path + ".error.txt", FileMode.CreateNew, FileAccess.Write));
            output.Write(error);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or ArgumentException or NotSupportedException) { }
    }

    static async Task<RenderTargetBitmap> RenderAsync(FrameworkElement element)
    {
        var scale = element.XamlRoot.RasterizationScale;
        if (!ValidSize(Math.Ceiling(element.ActualWidth * scale), Math.Ceiling(element.ActualHeight * scale)))
            throw new InvalidOperationException("Invalid preview size at the current display scale");
        var bitmap = new RenderTargetBitmap();
        await bitmap.RenderAsync(element);
        return bitmap;
    }

    // RenderTargetBitmap returns premultiplied BGRA. Blend one scan line at
    // a time so even a full-window dialog needs no second managed image.
    static void Overlay(byte[] target, int width, int height, int x, int y, int w, int h, IBuffer pixels)
    {
        var row = new byte[checked(w * 4)];
        using var data = DataReader.FromBuffer(pixels);
        int first = Math.Max(0, -x), end = Math.Min(width - x, w);
        for (int j = 0; j < h && j + y < height; j++)
        {
            data.ReadBytes(row);
            if (j + y < 0) continue;
            for (int i = first; i < end; i++)
            {
                var at = i * 4;
                var alpha = row[at + 3];
                if (alpha == 0) continue;
                var dest = ((j + y) * width + i + x) * 4;
                for (var c = 0; c < 4; c++)
                    target[dest + c] = (byte)Math.Min(255, row[at + c] + (target[dest + c] * (255 - alpha) + 127) / 255);
            }
        }
    }

    public static async Task CaptureAsync(FrameworkElement root, string path)
    {
        var bitmap = await RenderAsync(root);
        var (w, h) = (bitmap.PixelWidth, bitmap.PixelHeight);
        if (w < 320 || h < 200) throw new InvalidOperationException($"Invalid preview size {w}x{h}");
        var bits = new byte[checked(w * h * 4)];
        using (var input = DataReader.FromBuffer(await bitmap.GetPixelsAsync())) input.ReadBytes(bits);

        // WinUI places dialogs and their dimming layer on a separate canvas.
        // Render each canvas only once and only for this window's XAML root.
        var layers = VisualTreeHelper.GetOpenPopupsForXamlRoot(root.XamlRoot)
            .Where(p => p.IsOpen && p.Visibility == Visibility.Visible && p.Opacity > 0)
            .Select(p => p.Child).OfType<FrameworkElement>()
            .Select(child => VisualTreeHelper.GetParent(child) as Canvas ?? child)
            .Distinct().Reverse().ToArray();
        foreach (var layer in layers)
        {
            if (!layer.IsLoaded || layer.ActualWidth <= 0 || layer.ActualHeight <= 0) continue;
            var scale = root.XamlRoot.RasterizationScale;
            var bounds = layer.TransformToVisual(root).TransformBounds(
                new Windows.Foundation.Rect(0, 0, layer.ActualWidth, layer.ActualHeight));
            var overlay = await RenderAsync(layer);
            Overlay(bits, w, h, (int)Math.Round(bounds.X * scale), (int)Math.Round(bounds.Y * scale),
                overlay.PixelWidth, overlay.PixelHeight, await overlay.GetPixelsAsync());
        }
        // A collapsed or unpainted tree can yield a valid but flat PNG.
        var colors = new HashSet<int>();
        for (var i = 0; i < bits.Length && colors.Count < 8; i += 4 * 31)
            colors.Add(BitConverter.ToInt32(bits, i));
        if (colors.Count < 8) throw new InvalidOperationException("The window has not rendered a preview");
        var target = Path.GetFullPath(path);
        var tmp = Path.Combine(Path.GetDirectoryName(target)!, Path.GetRandomFileName());
        var output = new FileStream(tmp, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None, 65536, true);
        try
        {
            await using (output)
            {
                using var stream = output.AsRandomAccessStream();
                var encoder = await BitmapEncoder.CreateAsync(BitmapEncoder.PngEncoderId, stream);
                encoder.SetPixelData(BitmapPixelFormat.Bgra8, BitmapAlphaMode.Premultiplied, (uint)w, (uint)h, 96, 96, bits);
                await encoder.FlushAsync();
            }
            File.Move(tmp, target, overwrite: true);
        }
        catch
        {
            File.Delete(tmp);
            throw;
        }
    }
}
