import Foundation

/// Showing a sheet from a toolbar button can leave SwiftUI's presentation queued on the main run
/// loop with nothing to wake it: the app sat idle for half a minute and the sheet appeared only
/// when some unrelated event arrived. A block sent to the main queue wakes the loop, and the
/// queued presentation runs in that pass.
@MainActor
enum RunLoopKick {
    static func soon() {
        for delay in [0.0, 0.05, 0.25] {
            DispatchQueue.main.asyncAfter(deadline: .now() + delay) { CFRunLoopWakeUp(CFRunLoopGetMain()) }
        }
    }
}
