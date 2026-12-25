using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Navigation;
using Ursa.App.Services;

namespace Ursa.App.Pages;

/// <summary>
/// The account's share links, from every device: copy one again, or stop it. Made from Files
/// and Library (<see cref="ShareDialog"/>).
/// </summary>
public sealed partial class SharesPage : Page
{
    public Library Library => App.Library;
    private bool loading;

    public SharesPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e) => await LoadAsync();

    private async void OnOpenLink(object sender, RoutedEventArgs e) => await OpenLinkDialog.ShowAsync(XamlRoot);

    private async void OnRefresh(object sender, RoutedEventArgs e) => await LoadAsync();

    private async void OnRefreshAccelerator(KeyboardAccelerator sender, KeyboardAcceleratorInvokedEventArgs args)
    {
        args.Handled = true;
        await LoadAsync();
    }

    private async Task LoadAsync()
    {
        if (loading) return;
        loading = true;
        LoadingRing.IsActive = true;
        RefreshButton.IsEnabled = false;
        EmptyState.Visibility = Visibility.Collapsed;
        try
        {
            var all = await Library.Shares.ListAsync();
            Links.ItemsSource = all;
            ErrorBar.IsOpen = false;
            int live = all.Count(l => !l.IsExpired);
            HeaderSummary.Text = all.Count == 0 ? "" :
                $"{all.Count:N0} link{(all.Count == 1 ? "" : "s")} · {live:N0} active";
            EmptyState.Visibility = all.Count == 0 ? Visibility.Visible : Visibility.Collapsed;
        }
        catch (Exception ex)
        {
            ErrorBar.Title = "Couldn't load your links";
            ErrorBar.Message = ex.Message;
            ErrorBar.IsOpen = true;
        }
        finally
        {
            LoadingRing.IsActive = false;
            RefreshButton.IsEnabled = true;
            loading = false;
        }
    }

    private void OnCopy(object sender, RoutedEventArgs e)
    {
        if ((sender as FrameworkElement)?.DataContext is not ShareLink link) return;
        ShareDialog.CopyText(link.Url);
        NoteBar.Severity = InfoBarSeverity.Success;
        NoteBar.Title = "";
        NoteBar.Message = $"Copied the link to {link.Title}.";
        NoteBar.IsOpen = true;
    }

    private async void OnStop(object sender, RoutedEventArgs e)
    {
        if (sender is not Button button || button.DataContext is not ShareLink link) return;
        var dialog = new ContentDialog
        {
            XamlRoot = XamlRoot,
            Title = $"Stop sharing {link.Title}?",
            Content = new TextBlock
            {
                Text = "The link stops working. People who already downloaded the files keep them.",
                TextWrapping = TextWrapping.Wrap,
            },
            PrimaryButtonText = "Stop sharing",
            CloseButtonText = "Cancel",
            DefaultButton = ContentDialogButton.Close,
        };
        if (await dialog.ShowAsync() != ContentDialogResult.Primary) return;
        button.IsEnabled = false;
        try
        {
            var report = await Library.Shares.StopAsync(link.Id);
            ErrorBar.IsOpen = false;
            if (report.Gateway)
            {
                NoteBar.Severity = InfoBarSeverity.Success;
                NoteBar.Title = "";
                NoteBar.Message = $"Stopped sharing {link.Title}.";
            }
            else
            {
                // The gateway didn't answer: the nodes holding the files refuse it soon anyway.
                NoteBar.Severity = InfoBarSeverity.Warning;
                NoteBar.Title = $"Stopped sharing {link.Title}";
                NoteBar.Message = "The gateway couldn't be reached, so the link may still open for a moment. Your nodes will refuse it within a minute.";
            }
            NoteBar.IsOpen = true;
        }
        catch (Exception ex)
        {
            ErrorBar.Title = "Couldn't stop the link";
            ErrorBar.Message = ex.Message;
            ErrorBar.IsOpen = true;
            button.IsEnabled = true;
            return;
        }
        await LoadAsync();
    }
}
