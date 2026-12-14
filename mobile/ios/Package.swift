// swift-tools-version: 6.0

import Foundation
import PackageDescription

let packageDir = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let xcframeworkPath = packageDir
    .appendingPathComponent("Frameworks/RemoteBridgeMobileFFI.xcframework")
    .path
let hasRustFFI = FileManager.default.fileExists(atPath: xcframeworkPath)

var targets: [Target] = [
    .target(
        name: "RemoteBridgeMobile",
        dependencies: hasRustFFI ? ["RemoteBridgeMobileFFI"] : [],
        linkerSettings: hasRustFFI ? [
            .linkedFramework("Security"),
            .linkedFramework("SystemConfiguration"),
            .linkedFramework("ReplayKit"),
            .linkedFramework("CoreImage"),
            .linkedFramework("CoreMedia"),
            .linkedLibrary("resolv"),
        ] : []
    )
]

if hasRustFFI {
    targets.append(
        .binaryTarget(
            name: "RemoteBridgeMobileFFI",
            path: "Frameworks/RemoteBridgeMobileFFI.xcframework"
        )
    )
}

let package = Package(
    name: "RemoteBridgeMobile",
    platforms: [
        .iOS(.v17),
        .macOS(.v14),
    ],
    products: [
        // An xtool project contains one library product representing the main iOS app.
        .library(
            name: "RemoteBridgeMobile",
            targets: ["RemoteBridgeMobile"]
        ),
    ],
    targets: targets
)
