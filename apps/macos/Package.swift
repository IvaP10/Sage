// swift-tools-version: 6.1
import PackageDescription

let package = Package(
    name: "SageMac",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "SageMac", targets: ["SageMac"]),
        .executable(name: "sage-pdf-ocr-worker", targets: ["SagePDFOCRWorker"]),
    ],
    dependencies: [
        .package(
            url: "https://github.com/apple/swift-protobuf.git",
            exact: "1.38.1"
        ),
    ],
    targets: [
        .executableTarget(
            name: "SageMac",
            dependencies: [
                .product(name: "SwiftProtobuf", package: "swift-protobuf"),
                "SageDocumentOCR",
            ],
            path: "Sources/SageMac",
            swiftSettings: [
                .enableUpcomingFeature("StrictConcurrency"),
            ]
        ),
        .target(name: "SageDocumentOCR", path: "Sources/SageDocumentOCR"),
        .executableTarget(
            name: "SagePDFOCRWorker",
            dependencies: ["SageDocumentOCR"],
            path: "Sources/SagePDFOCRWorker"
        ),
        .testTarget(
            name: "SageDocumentOCRTests",
            dependencies: ["SageDocumentOCR"],
            path: "Tests/SageDocumentOCRTests"
        ),
        .testTarget(name: "SageMacTests", dependencies: ["SageMac"], path: "Tests/SageMacTests"),
    ]
)
