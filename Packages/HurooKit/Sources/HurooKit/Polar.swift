import Foundation

/// Polar, which sells Huroo Pro and issues its license keys. The license-key endpoints are
/// public: the app sends only the key and the organization, never a token.
struct Polar: Sendable {
  let api: URL
  let organization: String
  /// The License Keys benefit of Huroo Pro: a key from another product is refused.
  let benefit: String
  /// Polar's checkout link for Huroo Pro.
  let checkout: URL?

  static let production = Polar(
    api: URL(string: "https://api.polar.sh")!,
    organization: "99e61cc2-ebca-447f-b4ef-ef8c44f89763",
    benefit: "7acaae29-f85e-4245-a326-e8e75aad7586",
    checkout: URL(string: "https://buy.polar.sh/polar_cl_iRC16mo3V1U0dvdqX8ZURVYzbv0VD4ZTADVxb1ezMME")
  )

  static let sandbox = Polar(
    api: URL(string: "https://sandbox-api.polar.sh")!,
    organization: "448ce666-029e-469c-bc02-985cbc6c0a73",
    benefit: "ac8a638b-b261-4c96-b2b6-324383f88111",
    checkout: URL(
      string:
        "https://sandbox-api.polar.sh/v1/checkout-links/polar_cl_ni8iuhwtky4ZcNKyUhHDOzWTZ17UpMhIWl9M20TzL8W/redirect")
  )

  /// Development builds buy and activate in Polar's sandbox.
  static var current: Polar {
    #if DEBUG
      sandbox
    #else
      production
    #endif
  }

  var isConfigured: Bool { !organization.isEmpty && !benefit.isEmpty }

  /// What Polar says of a key.
  struct Key: Decodable, Sendable {
    let createdAt: Date
    let benefitId: String
  }

  struct Activation: Decodable, Sendable {
    let id: String
    let licenseKey: Key
  }

  enum Failure: LocalizedError {
    case notConfigured
    /// Polar doesn't know the key, or it was revoked.
    case invalidKey
    case otherProduct
    case refused(String)

    var errorDescription: String? {
      switch self {
      case .notConfigured: String(localized: "Huroo Pro can't be activated in this version.", bundle: .module)
      case .invalidKey: String(localized: "This license key isn't valid.", bundle: .module)
      case .otherProduct: String(localized: "This license key is for another product.", bundle: .module)
      case .refused(let detail): detail
      }
    }
  }

  typealias Send = @Sendable (URLRequest) async throws -> (Data, URLResponse)

  func activate(key: String, label: String, send: Send) async throws -> Activation {
    let activation: Activation = try await post(
      "activate",
      ["key": key, "organization_id": organization, "label": label],
      send: send
    )
    guard activation.licenseKey.benefitId == benefit else { throw Failure.otherProduct }
    return activation
  }

  func validate(key: String, activation: String, send: Send) async throws -> Key {
    try await post(
      "validate",
      ["key": key, "organization_id": organization, "activation_id": activation, "benefit_id": benefit],
      send: send
    )
  }

  func deactivate(key: String, activation: String, send: Send) async throws {
    let _: Empty = try await post(
      "deactivate",
      ["key": key, "organization_id": organization, "activation_id": activation],
      send: send
    )
  }

  private struct Empty: Decodable {}

  private func post<Response: Decodable>(_ action: String, _ body: [String: String], send: Send) async throws
    -> Response
  {
    guard isConfigured else { throw Failure.notConfigured }
    var request = URLRequest(url: api.appending(path: "v1/customer-portal/license-keys/\(action)"))
    request.httpMethod = "POST"
    request.setValue("application/json", forHTTPHeaderField: "Content-Type")
    request.httpBody = try JSONEncoder().encode(body)
    let (data, response) = try await send(request)
    let status = (response as? HTTPURLResponse)?.statusCode ?? 0
    switch status {
    case 204 where Response.self == Empty.self:
      return Empty() as! Response
    case 200..<300:
      return try Self.decoder.decode(Response.self, from: data)
    case 404:
      throw Failure.invalidKey
    default:
      let detail = (try? JSONDecoder().decode(ErrorBody.self, from: data))?.detail
      throw Failure.refused(detail ?? HTTPURLResponse.localizedString(forStatusCode: status))
    }
  }

  private struct ErrorBody: Decodable {
    let detail: String?
  }

  private static let decoder: JSONDecoder = {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    decoder.dateDecodingStrategy = .custom { decoder in
      let text = try decoder.singleValueContainer().decode(String.self)
      let precise = Date.ISO8601FormatStyle(includingFractionalSeconds: true)
      guard let date = (try? precise.parse(text)) ?? (try? Date.ISO8601FormatStyle().parse(text)) else {
        throw DecodingError.dataCorrupted(.init(codingPath: decoder.codingPath, debugDescription: text))
      }
      return date
    }
    return decoder
  }()
}
