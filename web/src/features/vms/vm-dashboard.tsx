import { useEffect, useMemo, useRef, useState } from 'react'
import axios from 'axios'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { MonitorPlay, Play, Plus, Power, Search, Server } from 'lucide-react'
import { toast } from 'sonner'
import { getVms, postVmAction, type VmSummary } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Header } from '@/components/layout/header'
import { Main } from '@/components/layout/main'
import { PageHeading } from '@/components/page-heading'
import { StatusDot } from '@/components/status-dot'
import { ThemeSwitch } from '@/components/theme-switch'
import {
  vmMetricsByName,
  vmRuntimeMetrics,
  type VmMetricSnapshot,
} from './metrics'

const EMPTY_VMS: VmSummary[] = []

export function VmDashboard() {
  const { data, isLoading, isError, error } = useQuery({
    queryKey: ['vms'],
    queryFn: getVms,
    refetchInterval: 2000,
  })
  const vms = data ?? EMPTY_VMS
  const latestMetricsRef = useRef<Map<string, VmMetricSnapshot>>(new Map())
  const [previousMetrics, setPreviousMetrics] = useState<
    Map<string, VmMetricSnapshot>
  >(new Map())
  useEffect(() => {
    setPreviousMetrics(latestMetricsRef.current)
    latestMetricsRef.current = vmMetricsByName(vms)
  }, [vms])
  const [search, setSearch] = useState('')

  const filteredVms = useMemo(() => {
    const term = search.toLowerCase()
    if (!term) return vms
    return vms.filter(
      (vm) =>
        vm.name.toLowerCase().includes(term) ||
        vm.state.toLowerCase().includes(term) ||
        (vm.network?.toLowerCase().includes(term) ?? false)
    )
  }, [vms, search])

  return (
    <>
      <Header fixed>
        <div className='relative w-full max-w-xs'>
          <Search className='absolute inset-y-0 start-3 my-auto size-4 text-muted-foreground' />
          <Input
            placeholder='Search VMs...'
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            className='ps-9'
          />
        </div>
        <div className='ms-auto flex items-center gap-2'>
          <ThemeSwitch />
        </div>
      </Header>
      <Main>
        <PageHeading
          eyebrow='Libvirt inventory'
          title='Virtual machines'
          description='Compute, storage, and console access for domains on this host.'
          actions={
            <Button asChild>
              <Link to='/vms/new'>
                <Plus className='size-4' />
                New VM
              </Link>
            </Button>
          }
        />

        <div className='overflow-x-auto border border-border bg-card'>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>State</TableHead>
                <TableHead>Resources</TableHead>
                <TableHead>Utilization</TableHead>
                <TableHead>Network</TableHead>
                <TableHead>Actions</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {isLoading ? (
                <Message>Loading VMs...</Message>
              ) : isError && !data ? (
                <Message>
                  <span>Could not load virtual machines.</span>
                  <span className='block text-destructive'>
                    {errorDetail(error, 'No reason was returned.')}
                  </span>
                </Message>
              ) : filteredVms.length === 0 ? (
                <Message>
                  {vms.length
                    ? `No virtual machines match "${search}".`
                    : 'No virtual machines found.'}
                </Message>
              ) : (
                filteredVms.map((vm) => (
                  <VmRow
                    key={vm.name}
                    vm={vm}
                    previousMetrics={previousMetrics.get(vm.name)}
                  />
                ))
              )}
            </TableBody>
          </Table>
        </div>
      </Main>
    </>
  )
}

function Message({ children }: { children: React.ReactNode }) {
  return (
    <TableRow>
      <TableCell colSpan={6} className='h-24 text-center text-muted-foreground'>
        {children}
      </TableCell>
    </TableRow>
  )
}

function errorDetail(error: unknown, fallback: string): string {
  const detail = axios.isAxiosError(error) ? error.response?.data?.detail : null
  return typeof detail === 'string' ? detail : fallback
}

function VmRow({
  vm,
  previousMetrics,
}: {
  vm: VmSummary
  previousMetrics?: VmMetricSnapshot
}) {
  const queryClient = useQueryClient()
  const [error, setError] = useState<string | null>(null)
  // One mutation per row: a shared mutation drops the callbacks of an earlier
  // in-flight action as soon as another row starts one.
  const action = useMutation({
    mutationFn: (verb: 'start' | 'shutdown') => postVmAction(vm.name, verb),
    onMutate: () => setError(null),
    onSuccess: async (_, verb) => {
      await queryClient.invalidateQueries({ queryKey: ['vms'] })
      toast.success(
        verb === 'start'
          ? `VM ${vm.name} started`
          : `VM ${vm.name} is shutting down`
      )
    },
    onError: (actionError) =>
      setError(errorDetail(actionError, 'The request failed.')),
  })
  const metrics = vmRuntimeMetrics(vm, previousMetrics)
  const running = vm.state === 'running'
  const consoleReady = running && vm.vnc
  const pendingVerb = action.isPending ? action.variables : undefined

  return (
    <TableRow>
      <TableCell>
        <Link
          to='/vms/$name'
          params={{ name: vm.name }}
          className='flex items-center gap-2 font-medium hover:underline'
        >
          <Server className='size-4 text-muted-foreground' />
          {vm.name}
        </Link>
      </TableCell>
      <TableCell>
        <StatusDot status={vm.state} />
      </TableCell>
      <TableCell>
        <span className='font-mono text-xs tabular-nums'>
          {vm.vcpus ?? '—'} CPU ·{' '}
          {vm.memoryMib ? `${Math.round(vm.memoryMib / 1024)} GiB` : '—'}
        </span>
      </TableCell>
      <TableCell>
        <span className='font-mono text-xs tabular-nums'>
          {metrics.cpu} · {metrics.memory}
        </span>
      </TableCell>
      <TableCell>{vm.network ?? '-'}</TableCell>
      <TableCell>
        <div className='flex items-center gap-2'>
          {vm.state === 'shutoff' ? (
            <Button
              variant='outline'
              size='sm'
              disabled={action.isPending}
              onClick={() => action.mutate('start')}
            >
              {pendingVerb === 'start' ? (
                'Starting…'
              ) : (
                <>
                  <Play className='size-4' />
                  Start
                </>
              )}
            </Button>
          ) : consoleReady ? (
            <Button variant='outline' size='sm' asChild>
              <Link to='/vms/$name/console' params={{ name: vm.name }}>
                <MonitorPlay className='size-4' />
                Console
              </Link>
            </Button>
          ) : (
            <Button variant='outline' size='sm' asChild>
              <Link to='/vms/$name' params={{ name: vm.name }}>
                Details
              </Link>
            </Button>
          )}
          {running && (
            <Button
              variant='ghost'
              size='sm'
              disabled={action.isPending}
              onClick={() => action.mutate('shutdown')}
            >
              {pendingVerb === 'shutdown' ? (
                'Shutting down…'
              ) : (
                <>
                  <Power className='size-4' />
                  Shutdown
                </>
              )}
            </Button>
          )}
        </div>
        {vm.state !== 'shutoff' && !vm.vnc && (
          <p className='text-xs text-muted-foreground'>VNC disabled</p>
        )}
        {error && (
          <p
            role='alert'
            className='mt-1 max-w-xs text-xs whitespace-normal text-destructive'
          >
            {error}
          </p>
        )}
      </TableCell>
    </TableRow>
  )
}
