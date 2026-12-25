using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Ursa.App.Services;
using Windows.ApplicationModel.DataTransfer;

namespace Ursa.App.Pages;

/// <summary>
/// "Share link…" from Files and Library: choose a name, how long it lasts, how many opens and an
/// optional passphrase, make the link, then copy it. One dialog: it stays open while the link is
/// made, shows a failure in place, and turns into the link when it's ready.
/// </summary>
internal static class ShareDialog
{
    private static readonly (string Label, long Ms)[] Expiries =
    [
        ("1 day", 24L * 3600 * 1000),
        ("7 days", 7L * 24 * 3600 * 1000),
        ("30 days", Shares.MaxExpiresMs),
    ];

    /// <param name="what">What is shared, for the title: a name, or "3 items".</param>
    public static async Task ShowAsync(XamlRoot root, IReadOnlyList<string> files, IReadOnlyList<string> folders, string what,
        IReadOnlyList<string>? albums = null)
    {
        if (files.Count == 0 && folders.Count == 0 && albums is not { Count: > 0 }) return;
        var shares = App.Library.Shares;

        // Links go through a gateway; without one there is nothing to make.
        if (await shares.GatewayAsync() is null)
        {
            var none = new ContentDialog
            {
                XamlRoot = root,
                Title = "Sharing needs a gateway",
                Content = new TextBlock
                {
                    Text = "A share link opens in a browser through a share gateway, and this copy of Ursa has none set up. Add one in Settings › Share gateway.",
                    TextWrapping = TextWrapping.Wrap,
                },
                PrimaryButtonText = "Open Settings",
                CloseButtonText = "Cancel",
                DefaultButton = ContentDialogButton.Primary,
            };
            if (await none.ShowAsync() == ContentDialogResult.Primary) App.Window?.ShowSettings();
            return;
        }

        var nameBox = new TextBox { Header = "Name", PlaceholderText = "Automatic" };
        var expiry = new ComboBox { Header = "Expires after", MinWidth = 160 };
        foreach (var (label, _) in Expiries) expiry.Items.Add(label);
        expiry.SelectedIndex = 1;
        var limit = new ToggleSwitch { Header = "Limit opens" };
        var opens = new NumberBox
        {
            Minimum = 1,
            Maximum = 100,
            Value = 10,
            SmallChange = 1,
            SpinButtonPlacementMode = NumberBoxSpinButtonPlacementMode.Compact,
            IsEnabled = false,
            VerticalAlignment = VerticalAlignment.Bottom,
            MinWidth = 120,
        };
        AutomationProperties.SetName(opens, "Number of opens");
        limit.Toggled += (_, _) => opens.IsEnabled = limit.IsOn;
        var limitRow = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 12, Children = { limit, opens } };
        // Plain text, not a PasswordBox: it is meant to be read and sent, and a passphrase nobody
        // typed (a password manager's fill) makes a link that opens for no one.
        var passphrase = new TextBox
        {
            Header = "Passphrase (optional)",
            PlaceholderText = "None",
            IsSpellCheckEnabled = false,
            IsTextPredictionEnabled = false,
        };
        var passHint = new TextBlock
        {
            Text = "With one, the link asks for it before showing anything. Send it separately from the link.",
            Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"],
            Foreground = Ui.Secondary,
            TextWrapping = TextWrapping.Wrap,
            Margin = new Thickness(0, -8, 0, 0),
        };
        var direct = new ToggleSwitch { Header = "Direct downloads in Ursa", IsOn = true };
        var directHint = new TextBlock
        {
            Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"],
            Foreground = Ui.Secondary,
            TextWrapping = TextWrapping.Wrap,
            MaxWidth = 380,
            Margin = new Thickness(0, -8, 0, 0),
        };
        void DescribeDirect() => directHint.Text = direct.IsOn
            ? "Faster for people who open it in Ursa. Their app sees your account id and your nodes' addresses."
            : "Everything goes through the gateway, which hides your account and nodes.";
        direct.Toggled += (_, _) => DescribeDirect();
        DescribeDirect();
        var error = new InfoBar { Severity = InfoBarSeverity.Error, IsClosable = false, IsOpen = false };
        // Shown in place of the form while the link is made, so the dialog never just sits there.
        var working = new StackPanel
        {
            Spacing = 12,
            MinWidth = 380,
            Padding = new Thickness(0, 24, 0, 24),
            HorizontalAlignment = HorizontalAlignment.Center,
            Children =
            {
                new ProgressRing { IsActive = true, Width = 40, Height = 40 },
                new TextBlock
                {
                    Text = "Creating the link…",
                    Style = (Style)Application.Current.Resources["SubtitleTextBlockStyle"],
                    HorizontalAlignment = HorizontalAlignment.Center,
                },
                new TextBlock
                {
                    Text = "Encrypting the file list, telling your home nodes, and registering it with the gateway. This takes a few seconds.",
                    TextWrapping = TextWrapping.Wrap,
                    TextAlignment = TextAlignment.Center,
                    Foreground = Ui.Secondary,
                    MaxWidth = 380,
                },
            },
        };
        var form = new StackPanel
        {
            Spacing = 16,
            MinWidth = 380,
            Children = { nameBox, expiry, limitRow, passphrase, passHint, direct, directHint, error },
        };

        var scroller = new ScrollViewer { Content = form };

        var dialog = new ContentDialog
        {
            XamlRoot = root,
            Title = $"Share {what}",
            Content = scroller,
            PrimaryButtonText = "Create",
            CloseButtonText = "Cancel",
            DefaultButton = ContentDialogButton.Primary,
        };

        dialog.PrimaryButtonClick += async (d, args) =>
        {
            // Stay open: the link appears here, or the failure does.
            args.Cancel = true;
            var deferral = args.GetDeferral();
            int? uses = null;
            if (limit.IsOn)
            {
                if (double.IsNaN(opens.Value)) opens.Value = 10;
                uses = (int)Math.Clamp(Math.Round(opens.Value), 1, 100);
            }
            string? pass = string.IsNullOrEmpty(passphrase.Text) ? null : passphrase.Text;
            long ms = Expiries[Math.Max(0, expiry.SelectedIndex)].Ms;

            error.IsOpen = false;
            d.Content = working;
            d.IsPrimaryButtonEnabled = false;
            foreach (var c in new Control[] { nameBox, expiry, limit, opens, passphrase, direct }) c.IsEnabled = false;
            try
            {
                var link = await shares.CreateAsync(files, folders, nameBox.Text.Trim(), ms, uses, pass, direct.IsOn, albums);
                d.Content = Done(link, pass);
                d.Title = "Link ready";
                d.PrimaryButtonText = "";
                d.CloseButtonText = "Done";
                d.DefaultButton = ContentDialogButton.Close;
            }
            catch (Exception ex)
            {
                error.Title = "Couldn't make the link";
                error.Message = ex.Message;
                error.IsOpen = true;
                d.Content = scroller;
                d.IsPrimaryButtonEnabled = true;
                foreach (var c in new Control[] { nameBox, expiry, limit, passphrase, direct }) c.IsEnabled = true;
                opens.IsEnabled = limit.IsOn;
            }
            finally
            {
                deferral.Complete();
            }
        };
        await dialog.ShowAsync();
    }

    /// <summary>The link, to select or copy, and what it lets people do.</summary>
    private static StackPanel Done(ShareLink link, string? passphrase)
    {
        var url = new TextBox { Text = link.Url, IsReadOnly = true, FontFamily = new Microsoft.UI.Xaml.Media.FontFamily("Consolas"), TextWrapping = TextWrapping.Wrap };
        AutomationProperties.SetName(url, "Share link");
        url.Loaded += (_, _) => { url.Focus(FocusState.Programmatic); url.SelectAll(); };
        var copy = new Button { Content = "Copy", VerticalAlignment = VerticalAlignment.Top, Style = (Style)Application.Current.Resources["AccentButtonStyle"] };
        copy.Click += (_, _) =>
        {
            CopyText(link.Url);
            copy.Content = "Copied";
        };
        var row = new Grid { ColumnSpacing = 8 };
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        Grid.SetColumn(copy, 1);
        row.Children.Add(url);
        row.Children.Add(copy);

        var panel = new StackPanel { Spacing = 12, MinWidth = 380 };
        panel.Children.Add(new TextBlock
        {
            Text = $"Anyone with this link can open {link.Title} in a browser. It {link.ExpiryText.ToLowerInvariant()}.",
            TextWrapping = TextWrapping.Wrap,
        });
        panel.Children.Add(row);
        panel.Children.Add(Ui.Text($"{link.Detail} · {link.UsesText}", hint: true));
        if (link.Passphrase)
        {
            panel.Children.Add(new TextBlock
            {
                Text = passphrase is null
                    ? "It asks for a passphrase. Send that separately from the link."
                    : $"It asks for the passphrase “{passphrase}”. Send that separately from the link.",
                TextWrapping = TextWrapping.Wrap,
                Foreground = Ui.Secondary,
                IsTextSelectionEnabled = true,
            });
            if (passphrase is not null)
            {
                var copyPass = new Button { Content = "Copy passphrase" };
                copyPass.Click += (_, _) =>
                {
                    CopyText(passphrase);
                    copyPass.Content = "Copied";
                };
                panel.Children.Add(copyPass);
            }
        }
        panel.Children.Add(Ui.Text("You can copy or stop it later in Shared links.", hint: true));
        return panel;
    }

    public static void CopyText(string text)
    {
        var p = new DataPackage();
        p.SetText(text);
        Clipboard.SetContent(p);
    }
}
