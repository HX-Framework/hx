// The Secure Enclave half of hx's laptop key for code on a Mac. build.rs
// compiles this file into hx, and src/laptop_key_macos.rs calls its four
// functions.
//
// CryptoKit makes the P-256 key inside the Secure Enclave and gives hx only
// its `dataRepresentation`: the private key, encrypted by the Secure Enclave
// with a key of its own that never leaves it. Only this Mac's Secure Enclave
// can turn those bytes back into a key it signs with, so hx keeps them in a
// plain file. No keychain item is involved, so hx needs no entitlement: its
// Mac build is a command-line program whose code signature carries none, and
// the data-protection keychain, the only one that holds Secure Enclave keys,
// refuses such a program.
//
// Every function answers 0 when done, 1 when this Mac has no Secure Enclave,
// and 2 when it failed, with the reason in `err`. Bytes handed to hx come
// from malloc, and hx frees them.

import CryptoKit
import Foundation
import Security

private let done: Int32 = 0
private let noSecureEnclave: Int32 = 1
private let failed: Int32 = 2

public typealias Out = UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>
public typealias OutLen = UnsafeMutablePointer<Int>

/// Copies `bytes` into memory from malloc, for hx to free.
private func hand(_ bytes: Data, _ out: Out, _ outLen: OutLen) {
    let count = bytes.count
    guard let memory = malloc(max(count, 1)) else {
        out.pointee = nil
        outLen.pointee = 0
        return
    }
    let start = memory.assumingMemoryBound(to: UInt8.self)
    bytes.copyBytes(to: start, count: count)
    out.pointee = start
    outLen.pointee = count
}

private func fail(_ what: String, _ error: Error?, _ err: Out, _ errLen: OutLen) -> Int32 {
    let reason = error.map { String(describing: $0) } ?? "no reason given"
    hand(Data("\(what): \(reason)".utf8), err, errLen)
    return failed
}

private func bytes(_ start: UnsafePointer<UInt8>?, _ count: Int) -> Data {
    guard let start = start, count > 0 else { return Data() }
    return Data(bytes: start, count: count)
}

/// 1 when this Mac has a Secure Enclave, else 0: an Intel Mac without
/// Apple's T2 chip, or a virtual machine, such as GitHub's Mac runners.
@_cdecl("hx_se_available")
public func hxSeAvailable() -> Int32 {
    return SecureEnclave.isAvailable ? 1 : 0
}

/// Makes a key in the Secure Enclave and hands over its `dataRepresentation`
/// and its public point (X9.63: 0x04, X, Y). The key is for signing only,
/// signs with no prompt once the Mac has been unlocked after a restart, and
/// never leaves this Mac.
@_cdecl("hx_se_create")
public func hxSeCreate(_ key: Out, _ keyLen: OutLen, _ point: Out, _ pointLen: OutLen, _ err: Out, _ errLen: OutLen) -> Int32 {
    guard SecureEnclave.isAvailable else { return noSecureEnclave }
    var problem: Unmanaged<CFError>?
    guard let access = SecAccessControlCreateWithFlags(
        nil, kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly, .privateKeyUsage, &problem
    ) else {
        return fail("no access control for the key", problem.map { $0.takeRetainedValue() as Error }, err, errLen)
    }
    do {
        let made = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access)
        hand(made.dataRepresentation, key, keyLen)
        hand(made.publicKey.x963Representation, point, pointLen)
        return done
    } catch {
        return fail("CryptoKit made no key", error, err, errLen)
    }
}

/// The public point (X9.63) of the key with this `dataRepresentation`.
@_cdecl("hx_se_public_point")
public func hxSePublicPoint(_ key: UnsafePointer<UInt8>?, _ keyLen: Int, _ point: Out, _ pointLen: OutLen, _ err: Out, _ errLen: OutLen) -> Int32 {
    do {
        let opened = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: bytes(key, keyLen))
        hand(opened.publicKey.x963Representation, point, pointLen)
        return done
    } catch {
        return fail("CryptoKit cannot open the key", error, err, errLen)
    }
}

/// An ECDSA signature over SHA-256 of `message`, DER-encoded, by the key with
/// this `dataRepresentation`.
@_cdecl("hx_se_sign")
public func hxSeSign(
    _ key: UnsafePointer<UInt8>?, _ keyLen: Int, _ message: UnsafePointer<UInt8>?, _ messageLen: Int,
    _ signature: Out, _ signatureLen: OutLen, _ err: Out, _ errLen: OutLen
) -> Int32 {
    do {
        let opened = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: bytes(key, keyLen))
        let signed = try opened.signature(for: bytes(message, messageLen))
        hand(signed.derRepresentation, signature, signatureLen)
        return done
    } catch {
        return fail("CryptoKit did not sign", error, err, errLen)
    }
}
