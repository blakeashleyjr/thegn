import CoreGraphics
import Foundation

guard CommandLine.arguments.count == 2,
      let pidValue = Int32(CommandLine.arguments[1])
else {
    fputs("usage: capture-pid-window.swift PID\n", stderr)
    exit(2)
}

guard let entries = CGWindowListCopyWindowInfo(
    [.optionOnScreenOnly, .excludeDesktopElements],
    kCGNullWindowID
) as? [[String: Any]]
else {
    fputs("could not inspect on-screen window identities\n", stderr)
    exit(1)
}

let ownerPIDKey = kCGWindowOwnerPID as String
let numberKey = kCGWindowNumber as String
let layerKey = kCGWindowLayer as String
let boundsKey = kCGWindowBounds as String
let ownedWindows = entries.compactMap { entry -> Int? in
    guard (entry[ownerPIDKey] as? NSNumber)?.intValue == Int(pidValue),
          (entry[layerKey] as? Int) == 0,
          let number = entry[numberKey] as? Int,
          number > 0,
          let bounds = entry[boundsKey] as? [String: Any],
          let width = (bounds["Width"] as? NSNumber)?.doubleValue,
          let height = (bounds["Height"] as? NSNumber)?.doubleValue,
          width > 0,
          height > 0
    else {
        return nil
    }
    return number
}

guard ownedWindows.count == 1, let windowNumber = ownedWindows.first else {
    fputs("expected exactly one visible normal window for fixture PID \(pidValue); found \(ownedWindows.count)\n", stderr)
    exit(1)
}

print(windowNumber)
