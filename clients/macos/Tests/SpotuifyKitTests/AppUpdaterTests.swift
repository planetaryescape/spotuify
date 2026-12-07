import Foundation
import Testing
@testable import SpotuifyKit

struct AppUpdaterTests {
    /// The availability check and the installer must agree on where the DMG
    /// lives, or the app offers an update it then can't download.
    @Test func dmgURLPointsAtTheVersionedReleaseAsset() {
        let url = AppUpdater.dmgURL(version: "0.1.104")
        #expect(url?.absoluteString
            == "https://github.com/planetaryescape/spotuify/releases/download/v0.1.104/Spotuify-0.1.104.dmg")
    }

    @Test func codeSigningRequirementPinsBundleAndTeamID() {
        let req = AppUpdater.codeSigningRequirement
        #expect(req.contains("identifier \"com.bhekanik.spotuify\""))
        #expect(req.contains("certificate leaf[subject.OU] = \"WAVMJLFY95\""))
        #expect(req.contains("anchor apple generic"))
        #expect(req.contains("1.2.840.113635.100.6.1.13"))
    }

    @Test func verifyCodeSignatureRejectsUnsignedAndAdHocBundles() throws {
        let tempRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("spotuify-sig-test-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: tempRoot) }

        let appURL = tempRoot.appendingPathComponent("Fake.app")
        let macOSDir = appURL.appendingPathComponent("Contents/MacOS")
        try FileManager.default.createDirectory(at: macOSDir, withIntermediateDirectories: true)

        let infoPlist = """
        <?xml version="1.0" encoding="UTF-8"?>
        <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
        <plist version="1.0"><dict>
            <key>CFBundleIdentifier</key><string>com.bhekanik.spotuify</string>
            <key>CFBundleExecutable</key><string>Fake</string>
            <key>CFBundlePackageType</key><string>APPL</string>
        </dict></plist>
        """
        try infoPlist.write(
            to: appURL.appendingPathComponent("Contents/Info.plist"),
            atomically: true,
            encoding: .utf8
        )
        let exeURL = macOSDir.appendingPathComponent("Fake")
        try FileManager.default.copyItem(at: URL(fileURLWithPath: "/usr/bin/true"), to: exeURL)

        #expect(throws: UpdateError.self) {
            try AppUpdater.verifyCodeSignature(of: appURL)
        }

        let sign = Process()
        sign.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
        sign.arguments = ["--force", "--sign", "-", appURL.path]
        try sign.run()
        sign.waitUntilExit()
        #expect(sign.terminationStatus == 0)

        #expect(throws: UpdateError.self) {
            try AppUpdater.verifyCodeSignature(of: appURL)
        }
    }

    @Test func verifyCodeSignatureRejectsForeignSignedBinary() {
        let foreignBinary = URL(fileURLWithPath: "/usr/bin/true")
        #expect(throws: UpdateError.self) {
            try AppUpdater.verifyCodeSignature(of: foreignBinary)
        }
    }

    @Test func verifyCodeSignatureAcceptsInstalledDeveloperIDSignedAppAndRejectsTamperedCopy() throws {
        let installedApp = URL(fileURLWithPath: "/Applications/Spotuify.app")
        guard FileManager.default.fileExists(atPath: installedApp.path) else { return }

        try AppUpdater.verifyCodeSignature(of: installedApp)

        let tempRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("spotuify-tamper-test-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: tempRoot) }
        try FileManager.default.createDirectory(at: tempRoot, withIntermediateDirectories: true)

        let tamperedApp = tempRoot.appendingPathComponent("Spotuify.app")
        let ditto = Process()
        ditto.executableURL = URL(fileURLWithPath: "/usr/bin/ditto")
        ditto.arguments = [installedApp.path, tamperedApp.path]
        try ditto.run()
        ditto.waitUntilExit()
        #expect(ditto.terminationStatus == 0)

        let extraFile = tamperedApp.appendingPathComponent("Contents/Resources/tampered.txt")
        try "tampered".write(to: extraFile, atomically: true, encoding: .utf8)

        #expect(throws: UpdateError.self) {
            try AppUpdater.verifyCodeSignature(of: tamperedApp)
        }
    }
}
