import Foundation
import Vision
import CoreGraphics

private struct OcrLineOut: Encodable {
    let text: String
    let x: Double
    let y: Double
    let w: Double
    let h: Double
}

private struct OcrResponseOut: Encodable {
    let ok: Bool
    let lines: [OcrLineOut]
    let error: String?
}

private struct ScoredResult {
    let lines: [OcrLineOut]
    let avgConf: Float
    let totalChars: Int
    let hangulCount: Int
    let kanaCount: Int
}

private func countScripts(_ text: String) -> (hangul: Int, kana: Int) {
    var hangul = 0
    var kana = 0
    for scalar in text.unicodeScalars {
        let v = scalar.value
        if (0xAC00...0xD7A3).contains(v) || (0x1100...0x11FF).contains(v) || (0x3130...0x318F).contains(v) {
            hangul += 1
        } else if (0x3040...0x309F).contains(v) || (0x30A0...0x30FF).contains(v) {
            kana += 1
        }
    }
    return (hangul, kana)
}

/// Top-to-bottom rows, left-to-right inside a row. Rows are grouped explicitly because a
/// "nearly equal y" sort predicate is not transitive and yields an unspecified order.
private func readingOrder(_ lines: [OcrLineOut]) -> [OcrLineOut] {
    var rows: [[OcrLineOut]] = []
    for line in lines.sorted(by: { $0.y < $1.y }) {
        if let rowY = rows.last?.first?.y, line.y - rowY <= 0.015 {
            rows[rows.count - 1].append(line)
        } else {
            rows.append([line])
        }
    }
    return rows.flatMap { $0.sorted { $0.x < $1.x } }
}

@available(macOS 15.0, *)
private func performModernVision(
    img: CGImage,
    lang: String,
    fast: Bool
) async throws -> ScoredResult {
    var req = RecognizeTextRequest()
    req.recognitionLevel = fast ? .fast : .accurate
    req.usesLanguageCorrection = true
    req.automaticallyDetectsLanguage = false
    req.minimumTextHeightFraction = 0.015
    req.recognitionLanguages = [Locale.Language(identifier: lang)]

    let observations = try await req.perform(on: img)
    var lines: [OcrLineOut] = []
    var confSum: Float = 0
    var totalChars = 0
    var hangulTotal = 0
    var kanaTotal = 0

    for obs in observations {
        guard let top = obs.topCandidates(1).first else { continue }
        // Drop low-confidence symbol/border/artifact detections while keeping small crisp UI text
        if top.confidence < 0.28 { continue }
        let trimmed = top.string.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { continue }
        let bb = obs.boundingBox.cgRect
        let bx = Double(bb.origin.x)
        let bw = Double(bb.size.width)
        let bh = Double(bb.size.height)
        // Vision NormalizedRect cgRect has bottom-left origin -> flip to top-left 0..1
        let by = max(0.0, min(1.0, 1.0 - Double(bb.origin.y) - bh))
        lines.append(OcrLineOut(text: trimmed, x: bx, y: by, w: bw, h: bh))
        confSum += top.confidence
        totalChars += trimmed.count
        let sc = countScripts(trimmed)
        hangulTotal += sc.hangul
        kanaTotal += sc.kana
    }

    lines = readingOrder(lines)
    let avgConf = lines.isEmpty ? 0.0 : (confSum / Float(lines.count))
    return ScoredResult(
        lines: lines,
        avgConf: avgConf,
        totalChars: totalChars,
        hangulCount: hangulTotal,
        kanaCount: kanaTotal
    )
}

private func encodeJson(_ resp: OcrResponseOut) -> UnsafeMutablePointer<CChar>? {
    guard let data = try? JSONEncoder().encode(resp),
          let str = String(data: data, encoding: .utf8) else {
        return nil
    }
    return strdup(str)
}

@_cdecl("scripter_vision_free_str")
public func scripter_vision_free_str(_ ptr: UnsafeMutablePointer<CChar>?) {
    if let p = ptr {
        free(p)
    }
}

/// Runs Apple Vision OCR on a borrowed `CGImage` using macOS 15+ `RecognizeTextRequest`.
/// Avoids macOS 27.3's legacy `VNRecognizeTextRequest` / Latin-only E5RT Code 13 bug:
/// - `"en"`  -> `.fast` `en-US` (~4ms, 100% accurate English)
/// - `"ko"`  -> `.accurate` `ko-KR` (~73ms, Korean + English)
/// - `"ja"`  -> `.accurate` `ja-JP` (~78ms, Japanese + English)
/// - `"auto"` -> runs `ko-KR` & `ja-JP` accurate models (both also read English) and selects best script/confidence.
@_cdecl("scripter_vision_ocr_cgimage")
public func scripter_vision_ocr_cgimage(
    _ imgPtr: UnsafeRawPointer,
    _ langPtr: UnsafePointer<CChar>
) -> UnsafeMutablePointer<CChar>? {
    let img = Unmanaged<CGImage>.fromOpaque(imgPtr).takeUnretainedValue()
    let lang = String(cString: langPtr)

    guard #available(macOS 15.0, *) else {
        return encodeJson(OcrResponseOut(ok: false, lines: [], error: "macOS 15.0 이상이 필요합니다"))
    }

    let sem = DispatchSemaphore(value: 0)
    var response = OcrResponseOut(ok: false, lines: [], error: "OCR 실행 실패")

    Task.detached(priority: .userInitiated) {
        do {
            switch lang {
            case "en":
                let res = try await performModernVision(img: img, lang: "en-US", fast: true)
                response = OcrResponseOut(ok: true, lines: res.lines, error: nil)
            case "ko":
                let res = try await performModernVision(img: img, lang: "ko-KR", fast: false)
                response = OcrResponseOut(ok: true, lines: res.lines, error: nil)
            case "ja":
                let res = try await performModernVision(img: img, lang: "ja-JP", fast: false)
                response = OcrResponseOut(ok: true, lines: res.lines, error: nil)
            default:
                // Auto mode: run ko-KR and ja-JP accurate recognizers (both read English/ASCII cleanly
                // without hitting macOS 27.3's broken standalone en-US E5RT model)
                let koRes = try await performModernVision(img: img, lang: "ko-KR", fast: false)
                let jaRes = try await performModernVision(img: img, lang: "ja-JP", fast: false)

                let chosen: ScoredResult
                if jaRes.kanaCount > koRes.hangulCount && jaRes.kanaCount >= 2 {
                    chosen = jaRes
                } else if koRes.hangulCount > jaRes.kanaCount && koRes.hangulCount >= 2 {
                    chosen = koRes
                } else if koRes.lines.isEmpty && !jaRes.lines.isEmpty {
                    chosen = jaRes
                } else if jaRes.lines.isEmpty && !koRes.lines.isEmpty {
                    chosen = koRes
                } else {
                    let koScore = koRes.avgConf * Float(max(koRes.totalChars, 1))
                    let jaScore = jaRes.avgConf * Float(max(jaRes.totalChars, 1))
                    chosen = jaScore > koScore * 1.08 ? jaRes : koRes
                }
                response = OcrResponseOut(ok: true, lines: chosen.lines, error: nil)
            }
        } catch {
            response = OcrResponseOut(ok: false, lines: [], error: "Apple Vision OCR 실패: \(error.localizedDescription)")
        }
        sem.signal()
    }

    sem.wait()
    return encodeJson(response)
}
