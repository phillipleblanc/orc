import Foundation
import CoreImage
import CoreGraphics

public struct PhonePairingQR {
    public let image: CGImage

    public init(link: String) throws {
        guard let filter = CIFilter(name: "CIQRCodeGenerator") else { throw OrcError("QR generation is unavailable.") }
        filter.setValue(Data(link.utf8), forKey: "inputMessage")
        filter.setValue("M", forKey: "inputCorrectionLevel")
        let context = CIContext(options: [.useSoftwareRenderer: true])
        guard let output = filter.outputImage, let image = context.createCGImage(output, from: output.extent) else {
            throw OrcError("Could not generate a QR code. Copy the pairing link instead.")
        }
        self.image = image
    }
}
