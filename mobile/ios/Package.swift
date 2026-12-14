// swift-tools-version: 6.0

import Foundation
import PackageDescription

let packageDir = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let xcframeworkPath = packageDir
    .appendingPathComponent("Frameworks/RemoteBridgeMobileFFI.xcframework")
    .path
let hasRustFFI = FileManager.default.fileExists(atPath: xcframeworkPath)

#if os(macOS)
let iconResources: [Resource] = [.process("Assets.xcassets")]
let iconExcludes: [String] = []
#else
// On Linux/WSL, xtool embeds the app icon directly from xtool.yml (iconPath: AppIcon.png).
let iconResources: [Resource] = []
let iconExcludes: [String] = ["Assets.xcassets"]
#endif

var targets: [Target] = [
    .target(
        name: "RemoteBridgeMobile",
        dependencies: hasRustFFI ? ["RemoteBridgeMobileFFI"] : [],
        exclude: iconExcludes,
        resources: iconResources,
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
