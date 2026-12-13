import BrewPingCore
import SwiftUI

/// Uses the same in-process PairingStore as the desktop's background HTTP thread.
struct PairedDevicesView: View {
  @EnvironmentObject private var i18n: I18n
  @EnvironmentObject private var app: DesktopAppState
  @State private var snapshot: PairedDevicesSnapshot?
  @State private var failed = false
  @State private var loadFailed = false
  @State private var confirmation: String?

  var body: some View {
    VStack(alignment: .leading, spacing: 10) {
      HStack {
        Text(i18n.t(.devicesTitle)).font(LatteFont.sm.weight(.medium))
        Spacer()
        Button(i18n.t(.commonRefresh)) { refresh() }
          .buttonStyle(LatteButtonStyle(variant: .outline))
      }
      Text(i18n.t(.devicesHint)).font(LatteFont.xs)
        .foregroundStyle(Latte.mutedForeground)
      if failed || loadFailed {
        Text(i18n.t(.devicesError)).font(LatteFont.xs).foregroundStyle(.red)
      }
      if let snapshot {
        if snapshot.devices.isEmpty {
          Text(i18n.t(.devicesEmpty)).font(LatteFont.xs).foregroundStyle(Latte.mutedForeground)
        }
        ForEach(snapshot.devices) { device in
          HStack(alignment: .top, spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
              Text(device.name).font(LatteFont.xs).lineLimit(2)
              Text(device.platform).font(LatteFont.font10).foregroundStyle(Latte.mutedForeground)
              Text(device.lastSeenAt, style: .relative).font(LatteFont.font10)
                .foregroundStyle(Latte.mutedForeground)
            }
            Spacer()
            if device.revokedAt != nil {
              Text(i18n.t(.devicesRevoked)).font(LatteFont.xs).foregroundStyle(
                Latte.mutedForeground)
            } else {
              Button(i18n.t(.devicesRevoke)) { confirmation = device.id }
                .buttonStyle(LatteButtonStyle(variant: .outline))
            }
          }
          Divider()
        }
        if let legacy = snapshot.legacy {
          VStack(alignment: .leading, spacing: 5) {
            HStack {
              Text(i18n.t(.devicesLegacy)).font(LatteFont.xs)
              Spacer()
              if legacy.revokedAt != nil {
                Text(i18n.t(.devicesRevoked)).font(LatteFont.xs)
              } else {
                Button(i18n.t(.devicesRevoke)) { confirmation = "legacy" }
                  .buttonStyle(LatteButtonStyle(variant: .outline))
              }
            }
            Text(i18n.t(.devicesLegacyHint)).font(LatteFont.font10)
              .foregroundStyle(Latte.mutedForeground)
          }
        }
        if snapshot.devices.contains(where: { $0.revokedAt == nil })
          || snapshot.legacy?.revokedAt == nil && snapshot.legacy != nil
        {
          Button(i18n.t(.devicesRevokeAll)) { confirmation = "all" }
            .buttonStyle(LatteButtonStyle(variant: .outline))
        }
      }
    }
    .padding(12)
    .background(Latte.card)
    .overlay(RoundedRectangle(cornerRadius: 8).stroke(Latte.border))
    .confirmationDialog(
      i18n.t(.devicesConfirm),
      isPresented: Binding(
        get: { confirmation != nil }, set: { if !$0 { confirmation = nil } }
      ), titleVisibility: .visible
    ) {
      if let id = confirmation {
        Button(i18n.t(.devicesRevoke), role: .destructive) {
          do {
            if id == "all" {
              try PairingStore.shared.revokeAllDevices()
            } else if try !PairingStore.shared.revokeDevice(id) {
              failed = true
              confirmation = nil
              reloadSnapshot()
              return
            }
            failed = false
          } catch { failed = true }
          confirmation = nil
          reloadSnapshot()
          Task { await app.refreshSecurity() }
        }
      }
      Button(i18n.t(.devicesCancel), role: .cancel) { confirmation = nil }
    } message: {
      if confirmation == "legacy"
        || confirmation == "all" && snapshot?.legacy != nil && snapshot?.legacy?.revokedAt == nil
      {
        Text(i18n.t(.devicesLegacyHint))
      }
    }
    .task {
      while !Task.isCancelled {
        reloadSnapshot()
        try? await Task.sleep(nanoseconds: 5_000_000_000)
      }
    }
  }

  private func reloadSnapshot() {
    do {
      snapshot = try PairingStore.shared.pairedDevices()
      loadFailed = false
    } catch {
      snapshot = nil
      loadFailed = true
    }
  }
  private func refresh() {
    failed = false
    reloadSnapshot()
  }
}
