import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { beforeEach, describe, expect, test, vi } from 'vitest'
import { render } from 'vitest-browser-react'
import { userEvent } from 'vitest/browser'
import { getVms, postVmAction, type VmSummary } from '@/lib/api'
import { VmDashboard } from './vm-dashboard'

vi.mock('@/lib/api', () => ({
  createVm: vi.fn(),
  deleteVm: vi.fn(),
  getVms: vi.fn(),
  postVmAction: vi.fn(),
  updateVm: vi.fn(),
}))

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children: React.ReactNode }) => (
    <a href='/'>{children}</a>
  ),
}))

vi.mock('@/components/layout/header', () => ({
  Header: ({ children }: { children: React.ReactNode }) => (
    <header>{children}</header>
  ),
}))
vi.mock('@/components/layout/main', () => ({
  Main: ({ children }: { children: React.ReactNode }) => (
    <main>{children}</main>
  ),
}))
vi.mock('@/components/search', () => ({ Search: () => null }))
vi.mock('@/components/theme-switch', () => ({ ThemeSwitch: () => null }))

function vm(name: string, state: VmSummary['state'], vnc = true): VmSummary {
  return { name, state, id: null, vnc, cdroms: [] }
}

function renderDashboard() {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <VmDashboard />
    </QueryClientProvider>
  )
}

describe('VmDashboard', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    vi.mocked(getVms).mockImplementation(() => new Promise(() => {}))
    vi.mocked(postVmAction).mockResolvedValue(undefined)
  })

  test('does not loop while the initial VM query is pending', async () => {
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })

    await render(
      <QueryClientProvider client={queryClient}>
        <VmDashboard />
      </QueryClientProvider>
    )
    await new Promise((resolve) => requestAnimationFrame(resolve))

    expect(consoleError.mock.calls.flat().join(' ')).not.toContain(
      'Maximum update depth exceeded'
    )
    consoleError.mockRestore()
  })

  test('offers the next action by state without destructive actions', async () => {
    vi.mocked(getVms).mockResolvedValue([
      vm('alpha', 'shutoff'),
      vm('bravo', 'running'),
      vm('charlie', 'running', false),
      vm('delta', 'paused'),
    ])
    const screen = await renderDashboard()
    const alpha = screen.getByRole('row', { name: /alpha/ })
    const bravo = screen.getByRole('row', { name: /bravo/ })
    const charlie = screen.getByRole('row', { name: /charlie/ })
    const delta = screen.getByRole('row', { name: /delta/ })

    await expect
      .element(alpha.getByRole('button', { name: 'Start' }))
      .toBeEnabled()
    await expect
      .element(bravo.getByRole('link', { name: 'Console' }))
      .toBeVisible()
    await expect
      .element(charlie.getByRole('link', { name: 'Details' }))
      .toBeVisible()
    await expect
      .element(charlie.getByRole('button', { name: 'Shutdown' }))
      .toBeEnabled()
    await expect.element(charlie.getByText('VNC disabled')).toBeVisible()
    await expect
      .element(delta.getByRole('link', { name: 'Details' }))
      .toBeVisible()
    await expect
      .element(alpha.getByRole('button', { name: 'Shutdown' }))
      .not.toBeInTheDocument()
    await expect
      .element(
        screen.getByRole('button', { name: /destroy|delete|force power off/i })
      )
      .not.toBeInTheDocument()
  })

  test('shows a failed start on its row while another VM is starting', async () => {
    vi.mocked(getVms).mockResolvedValue([
      vm('alpha', 'shutoff'),
      vm('bravo', 'shutoff'),
    ])
    vi.mocked(postVmAction).mockImplementation((name) =>
      name === 'alpha'
        ? Promise.reject({
            isAxiosError: true,
            response: { data: { detail: 'failed to start domain alpha' } },
          })
        : new Promise<void>(() => {})
    )
    const screen = await renderDashboard()

    await userEvent.click(
      screen.getByRole('row', { name: /alpha/ }).getByRole('button', {
        name: 'Start',
      })
    )
    await userEvent.click(
      screen.getByRole('row', { name: /bravo/ }).getByRole('button', {
        name: 'Start',
      })
    )

    await expect
      .element(screen.getByRole('alert'))
      .toHaveTextContent('failed to start domain alpha')
    expect(vi.mocked(postVmAction)).toHaveBeenCalledWith('alpha', 'start')
    expect(vi.mocked(postVmAction)).toHaveBeenCalledWith('bravo', 'start')
    await expect
      .element(screen.getByRole('button', { name: 'Starting…' }))
      .toBeDisabled()
  })

  test('separates a failed load from an empty host', async () => {
    vi.mocked(getVms).mockRejectedValue({
      isAxiosError: true,
      response: { data: { detail: 'libvirt is unavailable' } },
    })
    const screen = await renderDashboard()

    await expect
      .element(screen.getByText('Could not load virtual machines.'))
      .toBeVisible()
    await expect
      .element(screen.getByText('libvirt is unavailable'))
      .toBeVisible()
    await expect
      .element(screen.getByText('No virtual machines found.'))
      .not.toBeInTheDocument()

    await screen.unmount()
    vi.mocked(getVms).mockRejectedValue(new Error('socket hang up'))
    const silent = await renderDashboard()

    await expect
      .element(silent.getByText('No reason was returned.'))
      .toBeVisible()
  })

  test('reports an empty host', async () => {
    vi.mocked(getVms).mockResolvedValue([])
    const screen = await renderDashboard()

    await expect
      .element(screen.getByText('No virtual machines found.'))
      .toBeVisible()
  })

  test('reports a search that matches no VM', async () => {
    vi.mocked(getVms).mockResolvedValue([vm('alpha', 'shutoff')])
    const screen = await renderDashboard()

    await expect
      .element(screen.getByRole('link', { name: 'alpha' }))
      .toBeVisible()
    await userEvent.type(screen.getByPlaceholder('Search VMs...'), 'zzz')

    await expect
      .element(screen.getByText('No virtual machines match "zzz".'))
      .toBeVisible()
  })
})
