import { Bank } from '@phosphor-icons/react'
import { SidecarSessionPanel } from "@/components/sync/SidecarSessionPanel"

interface SgPanelProps {
  onConnected?: () => void
}

/** Société Générale: client number and secret code, then an approval in the SG app. */
export function SgPanel({ onConnected }: SgPanelProps = {}) {
  return (
    <SidecarSessionPanel
      provider="sg"
      translationPrefix="sync.sg"
      fieldIdPrefix="sg"
      loginIcon={Bank}
      appPush
      onConnected={onConnected}
    />
  )
}
