import { describe, expect, test } from 'vitest'
import vmStatesJson from '../../../fixtures/vm-states.json?raw'
import {
  API_TOKEN_STORAGE_KEY,
  VM_LIFECYCLE_ACTIONS,
  getApiToken,
  installJobSchema,
  managedImageSchema,
  managedIsoSchema,
  managedResourceSchema,
  networkSummarySchema,
  setApiToken,
  vmSummarySchema,
  vmStateSchema,
} from './api'

describe('VM API contract', () => {
  test('accepts every backend VM state', () => {
    const states = JSON.parse(vmStatesJson) as unknown

    expect(vmStateSchema.options).toEqual(states)
    expect(vmStateSchema.array().parse(states)).toEqual([
      'nostate',
      'running',
      'blocked',
      'paused',
      'shutdown',
      'shutoff',
      'crashed',
      'pmsuspended',
      'unknown',
    ])
  })

  test('limits VM mutations to supported lifecycle actions', () => {
    expect(VM_LIFECYCLE_ACTIONS).toEqual([
      'start',
      'shutdown',
      'destroy',
      'reboot',
      'reset',
      'suspend',
      'resume',
    ])
  })

  test('stores the API token in session storage', () => {
    setApiToken('secret')

    expect(getApiToken()).toBe('secret')
    expect(sessionStorage.getItem(API_TOKEN_STORAGE_KEY)).toBe('secret')

    setApiToken('')
    expect(getApiToken()).toBe('')
    expect(sessionStorage.getItem(API_TOKEN_STORAGE_KEY)).toBeNull()
  })

  test('normalizes numeric domain IDs and accepts null disk options', () => {
    const vm = { name: 'fedora', state: 'running', vnc: true }
    const disk = { path: '/var/lib/qtr/fedora.qcow2', format: 'qcow2' }
    const summary = vmSummarySchema.parse({
      ...vm,
      id: 1,
      disks: [{ ...disk, cache: null, io: null }, disk],
    })

    expect(summary.id).toBe('1')
    expect(summary.disks).toEqual([{ ...disk, cache: null, io: null }, disk])
    expect(vmSummarySchema.parse({ ...vm, id: '01' }).id).toBe('01')
    expect(vmSummarySchema.parse({ ...vm, id: null }).id).toBeNull()
    for (const id of [-1, 1.5, true]) {
      expect(vmSummarySchema.safeParse({ ...vm, id }).success).toBe(false)
    }
  })

  test('parses backend memory fields from the OpenAPI contract', () => {
    const vm = vmSummarySchema.parse({
      name: 'fedora',
      state: 'running',
      id: '1',
      vnc: true,
      memoryMib: 4096,
      graphics: 'vnc',
      metrics: {
        cpuTimeNs: 10,
        memoryUsedMib: 1024,
        memoryTotalMib: 4096,
        txBytes: 20,
        rxBytes: 30,
        sampledAtMs: 40,
      },
    })

    expect(vm.memoryMib).toBe(4096)
    expect(vm.metrics?.memoryUsedMib).toBe(1024)
    expect(
      vmSummarySchema.parse({
        name: 'media-vm',
        state: 'shutoff',
        id: null,
        vnc: false,
        cdroms: [
          {
            id: 'installer',
            target: 'sda',
            mediaId: 'Fedora.iso',
            sourcePath: '/var/lib/qtr/media/Fedora.iso',
          },
          { id: 'tools', target: 'sdb', mediaId: null, sourcePath: null },
        ],
      }).cdroms[1].mediaId
    ).toBeNull()
  })

  test('parses install jobs and managed resources', () => {
    const request = {
      name: 'fedora',
      mediaId: 'Fedora.iso',
      imageId: 'fedora.qcow2',
      sshAuthorizedKey: 'ssh-ed25519 AAAA',
      diskSize: '40GiB',
      memoryMib: 4096,
      vcpus: 2,
      network: 'default',
      hostname: null,
      mirror: 'official',
      timeoutSecs: 7200,
      verifyTimeoutSecs: 300,
      keepFailed: false,
    }
    expect(
      installJobSchema.parse({
        id: 'job-id',
        status: 'running',
        phase: 'installing',
        cancelRequested: false,
        request,
        error: null,
        createdAtMs: 1,
        startedAtMs: 2,
        finishedAtMs: null,
      }).request.imageId
    ).toBe('fedora.qcow2')
    expect(
      managedResourceSchema.parse({
        id: 'Fedora.iso',
        sizeBytes: 42,
        modifiedAtMs: null,
      }).modifiedAtMs
    ).toBeNull()
    expect(
      managedImageSchema.parse({
        id: 'data.qcow2',
        sizeBytes: 196608,
        virtualSizeBytes: 8 * 1024 ** 3,
        modifiedAtMs: null,
        format: 'qcow2',
        backingImageId: 'base.qcow2',
        status: 'ready',
        attachments: [
          {
            imageId: 'data.qcow2',
            vmName: 'fedora',
            vmState: 'shutoff',
            target: 'vdb',
            active: false,
          },
        ],
        reservedByJobId: null,
      }).backingImageId
    ).toBe('base.qcow2')
    expect(
      managedImageSchema.parse({
        id: 'debian.raw',
        sizeBytes: 1024,
        virtualSizeBytes: 1024,
        modifiedAtMs: 1,
        format: 'raw',
        backingImageId: null,
        status: 'ready',
        attachments: [],
        reservedByJobId: null,
      }).format
    ).toBe('raw')
    expect(
      managedIsoSchema.parse({
        id: 'Fedora.iso',
        sizeBytes: 42,
        modifiedAtMs: null,
        status: 'ready',
        attachments: [
          {
            mediaId: 'Fedora.iso',
            vmName: 'fedora',
            vmState: 'running',
            trayId: 'installer',
            target: 'sda',
            live: true,
            persistent: true,
          },
        ],
        reservedByJobIds: ['job-id'],
      }).attachments[0].trayId
    ).toBe('installer')
  })

  test('parses network inventory records', () => {
    expect(
      networkSummarySchema.parse({
        id: 'default',
        active: true,
        autostart: true,
        bridge: 'virbr0',
      }).bridge
    ).toBe('virbr0')
  })
})
