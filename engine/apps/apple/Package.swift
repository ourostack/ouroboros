// swift-tools-version: 6.1
import PackageDescription

let package = Package(
    name: "OuroCompanion",
    platforms: [.macOS(.v15)],
    products: [
        .library(name: "OuroCompanion", targets: ["OuroCompanion"]),
        .executable(name: "OuroCompanionApp", targets: ["OuroCompanionApp"]),
    ],
    dependencies: [
        .package(url: "https://github.com/ourostack/ouro-ui-apple.git", revision: "460d15af83f525a4414a17f3e309927973577e0e"),
    ],
    targets: [
        .target(
            name: "OuroCompanion",
            dependencies: [.product(name: "OuroHX", package: "ouro-ui-apple")],
            swiftSettings: [.swiftLanguageMode(.v6)]
        ),
        .executableTarget(
            name: "OuroCompanionApp",
            dependencies: ["OuroCompanion", .product(name: "OuroHX", package: "ouro-ui-apple")],
            swiftSettings: [.swiftLanguageMode(.v6)]
        ),
        .testTarget(
            name: "OuroCompanionTests",
            dependencies: ["OuroCompanion"],
            swiftSettings: [.swiftLanguageMode(.v6)]
        ),
    ]
)
