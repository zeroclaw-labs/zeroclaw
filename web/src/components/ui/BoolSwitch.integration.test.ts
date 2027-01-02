import assert from 'node:assert/strict';
import test from 'node:test';
import React, {createElement, useState} from 'react';
import {act, create, type ReactTestInstance, type ReactTestRenderer} from 'react-test-renderer';
import type {ToolPermissionGridValue} from '../ToolPermissionGrid.logic.ts';

const location={protocol:'http:',host:'localhost:42617',hostname:'localhost',port:'42617',pathname:'/cron',search:''};
const storage={getItem:()=>null,setItem(){},removeItem(){}};
const fakeWindow=Object.assign(new EventTarget(),{location,setTimeout,clearTimeout,setInterval,clearInterval});
Object.assign(globalThis,{React,window:fakeWindow,document:Object.assign(new EventTarget(),{activeElement:null}),location,localStorage:storage,sessionStorage:storage,IS_REACT_ACT_ENVIRONMENT:true});
const {default:Cron}=await import('../../pages/Cron.tsx');
const {default:ToolPermissionGrid}=await import('../ToolPermissionGrid.tsx');
const {default:FieldForm}=await import('../sections/FieldForm.tsx');
const {ConfigDraftProvider}=await import('../../lib/draftStore.tsx');
const {MemoryRouter}=await import('react-router-dom');
const {setLocale}=await import('../../lib/i18n.ts');
setLocale('en');

const json=(body:unknown,status=200)=>new Response(JSON.stringify(body),{status,headers:{'Content-Type':'application/json'}});
const flush=async()=>{for(let i=0;i<5;i++)await new Promise<void>(resolve=>setImmediate(resolve));};
function namedSwitch(root:ReactTestInstance,label:string){return root.findByProps({role:'switch','aria-label':label});}
function stateText(node:ReactTestInstance):string{return node.children.map(child=>typeof child==='string'?child:stateText(child)).join('');}
function assertSwitch(node:ReactTestInstance,enabled:boolean){
  assert.equal(node.props['aria-checked'],enabled);
  assert.equal(stateText(node),enabled?'On':'Off');
}

test('Cron catch-up switch is named, displays the persisted state, and disables while PATCH is pending',async()=>{
  let enabled=false;
  let complete:((response:Response)=>void)|undefined;
  const patches:unknown[]=[];
  globalThis.fetch=async(input,init)=>{
    const path=new URL(String(input),'http://localhost:42617').pathname;
    if(path==='/api/cron')return json([]);
    if(path==='/api/quickstart/state')return json({agents:['default']});
    if(path==='/api/cron/settings'){
      if(init?.method==='PATCH'){
        patches.push(JSON.parse(String(init.body)));
        return new Promise<Response>(resolve=>{complete=resolve;});
      }
      return json({enabled:true,catch_up_on_startup:enabled,max_run_history:20});
    }
    return json({});
  };
  let tree!:ReactTestRenderer;
  await act(async()=>{tree=create(createElement(Cron));await flush();});
  try{
    const control=()=>namedSwitch(tree.root,'Catch up missed jobs on startup');
    assertSwitch(control(),false);
    await act(async()=>{control().props.onClick();await flush();});
    assert.deepEqual(patches,[{catch_up_on_startup:true}]);
    assert.equal(control().props.disabled,true);
    assertSwitch(control(),false);
    enabled=true;
    await act(async()=>{complete!(json({enabled:true,catch_up_on_startup:enabled,max_run_history:20}));await flush();});
    assert.equal(control().props.disabled,false);
    assertSwitch(control(),true);
    await act(async()=>{control().props.onClick();await flush();});
    assert.deepEqual(patches,[{catch_up_on_startup:true},{catch_up_on_startup:false}]);
    await act(async()=>{complete!(json({message:'fixture failure'},503));await flush();});
    assert.equal(control().props.disabled,false);
    assertSwitch(control(),true);
  }finally{await act(async()=>tree.unmount());}
});

test('Strict allowlist uses the same named switch without changing permission intent',async()=>{
  globalThis.fetch=async()=>json([]);
  const changes:ToolPermissionGridValue[]=[];
  function Grid({disabled=false}:{disabled?:boolean}){
    const [value,setValue]=useState<ToolPermissionGridValue>({allowedTools:null,denyAllTools:false,excludedTools:['shell'],autoApprove:['read_file'],alwaysAsk:['write_file']});
    return createElement(ToolPermissionGrid,{id:'permission-fixture',value,disabled,onChange:next=>{changes.push(next);setValue(next);}});
  }
  let tree!:ReactTestRenderer;
  await act(async()=>{tree=create(createElement(Grid));await flush();});
  try{
    const control=()=>namedSwitch(tree.root,'Strict allowlist');
    assertSwitch(control(),false);
    await act(async()=>{control().props.onClick();await flush();});
    assertSwitch(control(),true);
    assert.equal(changes[0]?.denyAllTools,true);
    assert.deepEqual(changes[0]?.excludedTools,['shell']);
    assert.deepEqual(changes[0]?.autoApprove,['read_file']);
    assert.deepEqual(changes[0]?.alwaysAsk,['write_file']);
    await act(async()=>{tree.update(createElement(Grid,{disabled:true}));await flush();});
    assert.equal(control().props.disabled,true);
    await act(async()=>{control().props.onClick();await flush();});
    assert.equal(changes.length,1);
  }finally{await act(async()=>tree.unmount());}
});

test('generic boolean field retains staged behavior and its stable field name',async()=>{
  const writes:string[]=[];
  globalThis.fetch=async(input,init)=>{
    const path=new URL(String(input),'http://localhost:42617').pathname;
    if(init?.method==='PATCH')writes.push(path);
    if(path==='/api/config/list')return json({entries:[{path:'channels.show_tool_calls',category:'channels',kind:'bool',type_hint:'bool',populated:true,value:'false',is_secret:false}]});
    if(path==='/api/channels')return json([]);
    return json({});
  };
  let tree!:ReactTestRenderer;
  await act(async()=>{tree=create(createElement(MemoryRouter,null,createElement(ConfigDraftProvider,{children:createElement(FieldForm,{prefix:'channels'})})));await flush();});
  try{
    const control=()=>namedSwitch(tree.root,'Show Tool Calls');
    assertSwitch(control(),false);
    await act(async()=>{control().props.onClick();await flush();});
    assertSwitch(control(),true);
    assert.deepEqual(writes,[]);
  }finally{await act(async()=>tree.unmount());}
});
